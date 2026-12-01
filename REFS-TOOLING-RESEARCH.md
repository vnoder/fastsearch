# ReFS 开源工具全景调研

> 调研对象：微软 ReFS（Resilient File System）的**开源解析与索引工具**。
> 调研时间：2026-12-01。所有条目均给出可复核的证据行；未核实的内容单独隔离在 §6。
> 配套文档：`REFS-RESEARCH.md`（本仓库自身改造视角，Issue #1），本文档是**外部生态视角**，两者不重叠。

---

## 独立复核记录（2026-12-01）

初稿由子代理产出后，对**其余 12 个仓库**逐个做了独立探活与原文比对，结论如下（复核手段：`github.com/<owner>/<repo>` HTTP 状态码 + shields.io star 端点 + raw.githubusercontent 拉 README/文档原文 + crates.io / PyPI 元数据 API）：

| 条目 | 复核动作 | 结果 |
|---|---|---|
| `libfsrefs` 只实现 v1 | 拉 README 原文 | ✅ `Status: experimental`，支持 `version 1`，`Unsupported: ReFS version 2 / version 3` |
| `libfsrefs` asciidoc 54KB、提 v3 但零 USN | 拉 asciidoc 统计 | ✅ 54,255 字节；`version 3` 出现 22 次；`USN` / `change journal` 各 **0** 次 |
| `xbqt/forefst` 覆盖 3.4–3.14 | 拉 README 首句 | ✅ 原文 “versions 3.4 through 3.14”；作者硕士论文题目即 *Forensic Analysis of ReFS Version 3.14* |
| `dissect.refs` 是占位包 | PyPI JSON | ✅ `version: 0.0`，summary = `Placeholder for future Dissect project` |
| `librefs` crate 的 repository 404 | 探活 | ✅ `ReFS-Linux/librefs` → 404，源码不可审查（已在 §6） |
| `unsound/openrefs`、`Forensics-Lab/ReadFS`、`Dafti/pyrefs`、`horensic/ARIN`、`wangfu91/UsnParser`、`SecurityRonin/usnjrnl-forensic` | 探活 + star | ✅ 全部存在，分别为 71 / 18 / 12 / 11 / 23 / 33 stars |
| **`Reverier-Xu/wxtla`（原 §3.10）** | 探活 + crates.io | ⚠️ **仓库 404，但 crate 真实存在**（详见 §6）。已从路线 A 主表与 §3.10 撤下，降级至 §6「未验证候选」 |

> 说明：`wxtla` 最初被误判为「完全不存在」，复核 crates.io 后发现 crate `wxtla` 0.3.1 确实发布过（221 次下载、2026-04-20），只是 `repository` 字段声明的 GitHub 仓库已不可访问。因此处理方式是**降级而非删除**——保留可核实的元数据，剔除不可审查的能力描述。

---

## 0. 一句话结论

**现状：取证离线解析用 `forefst` 或 `nvaert1986/linux-refs`；格式研究用 `libfsrefs` 的 asciidoc + `forefst` 的 `docs/`；活系统索引用 Everything 1.5（唯一原生支持 ReFS 的主流产品）；plaso / dissect / TSK / dfvfs 全线没有 ReFS 模块。**

---

## 1. 范围与方法

### 1.1 两条解读必须分开

「ReFS 支持」在工程上是两件完全不同的事，混谈会导致选型错误：

| 路线 | 含义 | 典型需求 | 技术前提 |
|---|---|---|---|
| **A. 磁盘格式解析** | 不挂载，直接读镜像/卷的字节流，解析 boot / SUPB / CHKP / Minstore B+tree / Container | 取证、离线镜像、损坏卷恢复、格式逆向 | 需要 on-disk 规格；版本差异大 |
| **B. 索引与检索** | 挂载状态下枚举文件、拿变更流、建倒排索引 | 文件搜索、桌面索引、实时监控 | 走 Win32 FSCTL；**不需要**懂磁盘格式 |

本仓库（fastsearch）的架构是「MFT 全量枚举 + USN 增量」，落在 B 路线；而 Issue 字面的「磁盘格式支持」落在 A 路线。两者工具生态几乎不重叠：A 路线的项目**没有一个**做索引，B 路线的项目**没有一个**解析磁盘结构。这一点是本次调研最重要的结构性发现。

### 1.2 核实标准与标注

- `[已核实]` = 本次实际访问仓库/文档/crates.io/PyPI 元数据，并附证据行（README 原文、文件树、包元数据）。
- `Observed` = 直接读到的原文或元数据；`Inferred` = 由多条 Observed 推出的判断；`Assumed` = 假设，附验证动作。
- **绝不**把 NTFS 工具改标签当作 ReFS 工具。`libfsntfs`、`dfir_ntfs`、`AnalyzeMFT`、`dissect.ntfs` 全部是 NTFS-only，本文单独列在 §5 作为「排除证据」。
- 无法确认的项目一律进 §6「未验证候选」，不计入结论。

---

## 2. 五个硬事实

### 2.1 事实一：ReFS 有 USN Journal，但记录是 V3，且默认不存在

| 维度 | 结论 | 标注 |
|---|---|---|
| 是否存在 | 存在。Microsoft ReFS overview 的功能对照表把 "USN journal" 标为 ReFS 支持 | Observed |
| 记录格式 | `USN_RECORD_V3`，`FileReferenceNumber` / `ParentFileReferenceNumber` 均为 `FILE_ID_128`（16 字节），最小记录 0x50 字节 | Observed |
| 落盘位置 | OID `0x520`（FS Metadata 目录）下的 "Change Journal" 文件——即 NTFS `$Extend\$UsnJrnl` 的对应物 | Observed |
| 存储形态 | **原地环形缓冲区**，4 KiB 分页；记录里的 USN 值等于该记录在日志内的虚拟字节偏移 | Observed |
| 默认状态 | **新建数据卷默认没有日志**，需 `fsutil usn createjournal` 才会创建；DFRWS APAC 2021 与 forefst 的实测语料都记录了这一行为 | Observed |
| 工具限制 | `fsutil usn enablerangetracking` 在 ReFS 上直接拒绝，报错原文：`A local NTFS volume is required for this operation` | Observed |
| 删除后恢复 | **不可 carving**。环形覆盖写，不存在 NTFS `$J` 那种稀疏文件留下的空洞历史 | Inferred（由环形结构 + 实测无残留推出） |

工程含义：任何「读 USN 拿变更」的实现，在 ReFS 上必须用 `MFT_ENUM_DATA_V1` / `READ_USN_JOURNAL_DATA_V1` 且 `MaxMajorVersion = 3`，否则拿到的是空的或解析错位的 V2 记录。而任何「离线恢复已删除的 USN 记录」的想法在 ReFS 上不成立。

### 2.2 事实二：Windows Search 在 ReFS 上没有官方支持声明

能查到的微软原文只有一句，且只提 NTFS/FAT32：

> "Windows Search supports gathering file start addresses on NTFS and FAT32 volumes. NTFS supports notification-based indexing, and FAT32 supports an incremental crawl…"

配套事实：

1. Gatherer 的 `file://` 协议处理器在 NTFS 上用 USN Change Journal 作为通知源（notification provider）——这是它比 FAT32 快的原因。
2. **没有任何微软页面声称 Windows Search 支持 ReFS**。
3. 社区普遍报告：把卷做成 Dev Drive（ReFS）后，索引通常被关闭/不可用。

判定：`Inferred`。这是「缺乏正面声明 + 机制上依赖 NTFS 通知源」的推断，**不是**微软的否定声明。真要下结论，需在目标机上实测：`控制面板 → 索引选项` 是否允许添加 ReFS 卷、以及 `SearchIndexer` 是否对该卷产生 crawl 记录。

### 2.3 事实三：Everything 是唯一原生支持 ReFS 的主流索引产品

voidtools 官方文档有独立的 ReFS 标签页，三句关键原文：

> "By default, Everything automatically indexes all local fixed ReFS volumes"
> "The ReFS USN Journal records changes… Everything uses the USN Journal to monitor changes to ReFS volumes"
> "Allocation delta is ignored for ReFS volumes and is always 0"

论坛里作者（void）本人的三条补充，解释了实现路径：

- 2024-09-28：「Everything has native support for ReFS… The initial index is slow as there's no Master File Table」——即首次索引不能靠 MFT 顺序读，只能走目录枚举。
- 2026-08-04：「ReFS uses `FileIdExtdDirectoryInfo` for indexing and the USN Journal for live updates」——**这就是完整机制**：`GetFileInformationByHandleEx(FileIdExtdDirectoryInfo)` 递归枚举拿 128-bit FileId + 名字，USN 只负责增量。
- 2026-04-16：「The USN Journal API for Dev Drives is currently broken. I'm using a workaround」——Dev Drive 上 USN API 有已知缺陷，作者用 workaround 绕。

工程含义：这是 B 路线唯一可对标的成熟实现。它证明了两件事：(a) 不需要 MFT 也能建全量索引；(b) 128-bit FileId 可以直接作为索引主键，无需压缩成 64 位。

### 2.4 事实四：ReFS 版本 ↔ Windows 版本映射

VBR 偏移 `0x28` 处是 `major.minor` 打包字节。两条独立来源（libfsrefs asciidoc 的表、forefst 的 `concepts/version_evolution`）在 3.4 之后基本一致，差异在于 forefst 有实测语料支撑更细的结构差异。

| 版本 | 对应系统 | 结构变化（forefst 实测） |
|---|---|---|
| 1.1 | Windows Server 2012 | 初版；16 KiB 元数据块 |
| 1.2 | Win8.1 / Server 2012 R2 / Win10 1507–1607 | 传统 v1 终版 |
| 2.0 / 2.2 | Server 2016 TP / Win10 预览 | 未 GA，现代系统不可挂载 |
| 3.1 | Server 2016 RTM | 3.x 起点；元数据块头 48→80 字节 |
| 3.2 / 3.3 | Win10 1703 / 1709 | 引入去重（Server 侧） |
| **3.4** | **Win10 1803 / Server 2019** | 长期支持基线 |
| 3.5 / 3.6 | Win11 预览 | 硬链接（仅新格式化卷） |
| **3.7** | **Win11 21H2 / Server 2022** | 对象表新增 3 个 schema；VBR flags `0x06 → 0x26`（硬链接位） |
| 3.8 | — | **未确认**（无公开语料） |
| **3.9** | **Win11 22H2** | 新增 Candidate Table，schema `0xe120` |
| **3.10** | **Win11 23H2** | checkpoint 根引用 104→48 字节；声明 CRC64；native-format 标记；heat engine（OID `0x30` / schema `0xe130`）；flags `0x26 → 0x66` |
| 3.11–3.13 | 未发布 | 无公开语料 |
| **3.14** | **Win11 24H2 / 25H2 / Server 2025** | 间接根列表 flag `0x0200`；回滚保护字段 flag `0x0400`（自 3.13 起）；schema `0x1E0/0x1F0/0x200`；可选 SHA-256 引用 72 字节 |

两条容易踩的坑（均 Observed）：

1. **旧卷挂到新系统会被就地升级**，VBR 直接写 3.14，但内部结构仍是旧的（靠 `CHKP` 标志位区分）。所以「看到 3.14 就按 3.14 解析」会读错。
2. **resident data 阈值在 format 3.11 变了**：≤3.10 主 `$DATA` 永不内联；≥3.11 小于 2 KiB 会内联。离线解析器若把「主数据流一定非驻留」写死，在 3.11+ 镜像上会失败。

### 2.5 事实五：NTFS 概念在 ReFS 里的对应物

没有 `$MFT`。这是所有 NTFS 工具无法平移的根本原因。

| NTFS | ReFS | 说明 |
|---|---|---|
| `$MFT` | 无 | 改为 13 棵 B+tree 根（VBR → SUPB → CHKP → 根数组） |
| 64 位 FRN | `HomeOID:FileID`（128 位） | 低 8 字节=目录内序号，高 8 字节=创建时所在目录的 OID |
| `$MFT` 记录号 | Object ID | 对象表主键；用户对象 ≥ `0x701` |
| `$Extend` | OID `0x520` FS Metadata 目录 | 系统元数据挂载点 |
| `$UsnJrnl` | `0x520` 下的 "Change Journal" | 记录格式 V3 |
| `$Secure` / `$SDS` / `$SII` / `$SDH` | OID `0x530` Security Descriptors | 按 Security ID 直接查，**没有** `$SII`/`$SDH` 那套索引 |
| `$LogFile` | MLog | 仅 redo，无 undo |
| `$Bitmap` | small / medium / container 三级分配器 | 无单一位图文件 |
| 双时间戳（`$SI` + `$FILE_NAME`） | **只有 `$SI`** | 没有 `$FILE_NAME` 那份副本，时间戳篡改检测失去对照 |
| `$UpCase` | OID `0x07/0x08` 成对 | |
| 卷信息 | OID `0x500/0x501` | |
| 根目录 | OID `0x600` = `/` | |
| 回收站 | OID `0x0D` Trash Table | |
| 重解析点 | OID `0x540/0x541` Reparse Point Index | |
| — | OID `0x09/0x0A` logfile-info 对 | NTFS 无对应 |
| — | OID `0x30` heat engine（3.10+） | NTFS 无对应 |

其它结构要点：文件定位是**两级** VCN → VLCN → PLCN，经 Container Table 转换；目录项类型 `0x10/0x20/0x30` 分别对应文件/目录/其它。

---

## 3. 路线 A：on-disk 结构解析器

### 3.1 速览

| 项目 | 语言 / 许可 | Stars | 维护 | ReFS 版本 | 一句话定位 |
|---|---|---|---|---|---|
| [libyal/libfsrefs](#32-libyallibfsrefs) | C / LGPL-3.0+ | ~202 | 活跃（2026-11） | **仅 v1** | 规格文档最全，代码最落后 |
| [xbqt/forefst](#33-xbqtforefst) | Python / GPL-3.0 | 7 | 活跃（v1.14.1） | **v3.4–3.14** | 覆盖最全，取证向 CLI |
| [nvaert1986/linux-refs](#34-nvaert1986linux-refs) | C / GPL-2.0 | 个位数 | 新建（2026-11） | **1.1/1.2 + 3.1–3.14** | 唯一横跨 v1+v3 且有 FUSE/内核驱动 |
| [unsound/openrefs](#35-unsoundopenrefs) | C / GPL-2.0+ | 68–71 | 活跃（2026-10） | 3.x（部分） | 库 + 7 个工具 + 实验内核驱动 |
| [SecurityRonin/refs-forensic](#36-securityroninrefs-forensic) | Rust / Apache-2.0 | 1 | 新（2026-07） | 仅 v3 | 代码质量最高，USN 未做 |
| [Forensics-Lab/ReadFS](#37-forensics-labreadfs) | Python / 未标注 | 18 | 低 | 3.4 | 只解析到表级，不出文件 |
| [Dafti/pyrefs](#38-daftipyrefs) | Python / MIT | 12 | 停滞 | 仅 1.1 | 教学向，含 GUI |
| [horensic/ARIN](#39-horensicarin) | Python / 无 LICENSE | 11 | **停更（2020-08）** | 3.x | 只做 Logfile + Change Journal |

> `Reverier-Xu/wxtla` 已从本表撤下：其 crate 存在但 `repository` 指向的仓库 404、源码不可审查，降级至 §6。

### 3.2 libyal/libfsrefs

- **仓库**：https://github.com/libyal/libfsrefs `[已核实]`
- **解析层次**：boot / SUPB / CHKP / Minstore B+tree / 对象表 / 容器表 / 目录项 / 属性 / data runs / 卷名对象——**文档层完整覆盖 v1 与 v3**，但**代码只实现 v1**。
- **README 原文（逐字）** `[已核实]`：

```
Status: experimental

Licence: LGPL-3.0-or-later

Read-only supported ReFS formats:
* version 1

Unsupported ReFS format features:
* ReFS version 2
* ReFS version 3

Planned:
* Finish library
```

- **版本支持**：v1（1.1 / 1.2）。**不要**把它当作 v3 解析器——这是最常见的一处误读。
- **语言/许可/stars/维护**：C，LGPL-3.0-or-later，~202 stars，最新提交 2026-11-04（"Changes for CI tests"）——**CI 在动，功能没动**。
- **关键旁证**：PR #10（dbrant）正在补充 v3.1 / 3.4 / 3.7 / 3.9 的解析，**仍未合并**。`[已核实]` 这直接说明主干不具备 v3 能力。
- **能力边界**：只读；有 `fsrefsinfo` 工具；无文件枚举 API 的完整实现；无 USN。
- **文档资产（这是它真正的价值）**：`documentation/Resilient File System (ReFS).asciidoc`，54,249 字节 `[已核实]`。内容涵盖卷头（`ReFS` 签名在 +3、`FSRS` 在 +16）、SUPB/CHKP/MSB+ 层级、v1 与 v3 元数据块头（48 vs 80 字节）、checkpoint trailer、Minstore B+tree、对象树、容器树、目录记录（0x10/0x20/0x30）、属性与 data runs、卷名对象。
- **文档缺口**：全文 **0 次**出现 `USN` / `journal` `[已核实]`。且大量字段标 `TODO` / `Unknown`。
- **上手成本**：读文档 1–2 天可建立整体心智模型；用它的代码做 v3 起点等于重写，不建议。LGPL 与静态链接的 Rust 项目集成成本高（需动态链接或进程隔离）。

### 3.3 xbqt/forefst

- **仓库**：https://github.com/xbqt/forefst ；文档站 https://xbpt.gitlab.io/forefst/ （源在仓库 `docs/`）`[已核实]`
- **作者/背景**：Baptiste Bonnet，比利时蒙斯大学硕士论文产物（2026）。
- **解析层次**：全栈。boot → SUPB → CHKP → 对象表 → 容器表 → Minstore B+tree → 目录项 → 属性 → 数据流，**外加 USN、MLog、快照、回收站、时间戳、安全描述符、重解析点**。
- **版本支持**：**3.4 – 3.14**，另含 Insider build 29574–29683 的观测。语料 124 个镜像 / 97 个不同卷 `[已核实]`。这是目前公开可查的最大 ReFS v3 语料集。
- **语言/许可/stars/维护**：Python（**仅标准库**，无第三方依赖），GPL-3.0，7 stars，49 commits，版本 v1.14.1。
- **CLI 子命令** `[已核实]`：`summary / files / search / details / usn / mlog / deleted / snapshots / timestomp / security / reparse / recyclebin / extract / timeline`。
- **文档资产**：`docs/` 下 25 个结构页、35 个概念页、11 个属性页 `[已核实]`。这是**目前唯一带实测证据的 v3 字段级参考**：每个字段都标注了「驱动观测」与「磁盘观测」双证据，可回溯到 claim register。
- **方法论透明**：明确声明代码由 LLM 辅助生成，并以「双证据 + 回归语料」作为质量门——这一点作者写在 README 里，不是推测。
- **能力边界**：
  - **只能吃镜像，不能碰设备**（无 live acquisition）；这是取证场景的硬约束。
  - Python 3.7+。
  - `refsanalysis.py` 冻结在 1.14.0，后续功能只在包内演进。
  - GPL-3.0：任何链接它的下游必须 GPL，商业产品基本不可用。
- **上手成本**：clone 即跑（纯标准库，零依赖，无需建虚拟环境）；读懂输出半天；要复用其解析逻辑需接受 GPL 并读 Python 源码（结构清晰、模块化好）。**综合上手成本最低、信息密度最高**。

### 3.4 nvaert1986/linux-refs

- **仓库**：https://github.com/nvaert1986/linux-refs `[已核实]`
- **解析层次**：全栈 + 镜像容器层。raw / VHDX / VHD / qcow2，GPT/MBR 分区表，512/4096 扇区。
- **版本支持**：**1.1 / 1.2 与 3.1 – 3.14**。这是唯一一个同时声明 v1 与 v3 全范围读取的项目——补上了 pyrefs（只 1.1）与 forefst（只 3.4+）之间的空洞。
- **语言/许可/stars/维护**：C，**GPL-2.0 only**（注意不是 "or later"），创建 2026-11-22，23 commits，release 1.5.1；stars 在两次快照中分别为 2 与 8，故记作「个位数」。
- **工具集** `[已核实]`：`refs-info / refs-ls / refs-cat / refs-extract / refs-recover / refs-log / refs-usn`，FUSE 挂载 `refs-fuse`，以及一个内核驱动。
- **特性**：ADS、硬链接、符号链接、去重/块克隆、完整性校验和、EFS（需用户密钥，仅 tools/FUSE 路径）；**不支持 BitLocker**；**从不写盘**。
- **工程质量信号**：clean-room 流程、fuzz + KASAN/UBSAN；roadmap 2.x = 写支持（即当前确认只读）。
- **能力边界**：新项目（2026-11 创建），无长期语料背书；GPL-2.0 only 传染性强；`refs-usn` 是新项目里少见的 USN 解析入口。
- **上手成本**：需 C 构建链 + FUSE；文档量远小于 forefst；适合「要一个能 mount 的 C 实现」而不是「要一份规格」。**风险：项目太新，接口会变。**

### 3.5 unsound/openrefs

- **仓库**：https://github.com/unsound/openrefs （2026-11-23 更名为 "OpenReFS"）`[已核实]`
- **解析层次**：`librefs` 库 + 工具层 `redb / refscat / refsimage / refsinfo / refslabel / refsls / refs-fuse`，另有 `targets/linux` 下的**实验性 Linux 内核驱动**。
- **版本支持**：3.x 部分能力。有一条提交 `node.c: Lower ReFS version requirement for dynamic level 2 list layout` `[已核实]`，说明版本门控是真实存在的、且在逐步放宽。
- **语言/许可/stars/维护**：C，GPL-2.0+，68–71 stars，创建 2023-03-28，release 2026.9.2 / 2026.10.23——仍在推进。
- **能力边界**：README 自述格式未公开、「cannot yet be fully relied upon」`[已核实]`。即作者自己不建议用于生产取证。
- **上手成本**：中。代码可读性好（C、模块清晰），适合作为「想自己写 FUSE/驱动」的参考骨架，不适合作为正确性基线。

### 3.6 SecurityRonin/refs-forensic

- **仓库**：https://github.com/SecurityRonin/refs-forensic ；crates：`refs-core` 0.1.0、`refs-forensic` 0.1.0 `[已核实]`
- **解析层次**：boot VBR → 版本检测 → SUPB → checkpoint → object table → container 虚拟地址解析 → Minstore B+tree 遍历 → 目录遍历。
- **版本支持**：**仅 v3**，非 v3 卷直接报错拒绝。
- **语言/许可/stars/维护**：Rust，Apache-2.0，1 star，33 commits，创建 2026-07-16；两个 crate 同日（2026-07-16）发布，下载量分别 201 / 43。
- **工程质量**：`#![forbid(unsafe_code)]`、100% line coverage、fuzz `[已核实]`。这是全表里工程规范最强的一个。
- **能力边界（作者自述，逐条）** `[已核实]`：
  - 结构元数据能力自评 **Tier-2**（不是完整解析）；
  - 非驻留目录恢复被 oracle 阻塞（"oracle-blocked on non-resident directory recovery"）；
  - 「File-content extraction and USN journal parsing are later phases」——**USN 明确未做**。
- **上手成本**：低（`cargo add refs-core`），但**只能拿到结构层**，要文件内容与 USN 得自己补。许可证最友好（Apache-2.0），是商业闭源集成的唯一现实选项。

### 3.7 Forensics-Lab/ReadFS

- **仓库**：https://github.com/Forensics-Lab/ReadFS `[已核实]`
- **解析层次**：ReFS 3.4 的 boot sector / superblock / checkpoint / MSB+ 节点；输出 Object ID、Schema、Container、Parent-Child 四张表（含重复项）。
- **版本支持**：3.4。
- **语言/许可/stars/维护**：Python，**仓库无 LICENSE 文件**，18 stars，123 commits，创建 2022-10-15。
- **能力边界**：**不作文件/目录列举，不作恢复**——README 的 "What's next" 里明确列着；GUI 未完成。本质是「结构表的可视化 dump 器」。
- **上手成本**：低，但产出的是表不是文件。适合学习 MSB+ 遍历，不适合直接产出取证结论。

### 3.8 Dafti/pyrefs

- **仓库**：https://github.com/Dafti/pyrefs （含 `Igor` GUI）`[已核实]`
- **解析层次**：v1 基础结构。
- **版本支持**：README 原文：「still very immature … only been tested with partitions using ReFS version 1.1」`[已核实]`。
- **语言/许可/stars/维护**：Python，MIT，12 stars，96 commits，创建 2018-08-28；基于 Henry Georges 的论文。
- **能力边界**：v1.1 单点验证；无 v3。
- **上手成本**：低，但仅具教学/历史价值。

### 3.9 horensic/ARIN

- **仓库**：https://github.com/horensic/ARIN （Awesome ReFS Investigation tool）`[已核实]`
- **解析层次**：**只做两块**——ReFS Logfile（MLog）与 Change Journal，面向 3.x。
- **语言/许可/stars/维护**：Python 3.6.8 + PyQt5，**无 LICENSE 文件**，11 stars，18 commits，**最后提交 2020-08**（停更）。
- **能力边界**：README 自述 research-grade。无 boot/SUPB/对象树解析——不能独立打开镜像，只能吃已解析出的日志数据。
- **上手成本**：中高（Python 3.6.8 + PyQt5 环境老旧；无许可证意味着法律上不可复用）。
- **价值**：如果你想看「ReFS 的 Change Journal 长什么样、怎么按记录切分」，它是除 forefst 外唯一专注此处的开源代码；但**不要**把它当解析器底座。

> §3.10 原为 `Reverier-Xu/wxtla`，因仓库 404、源码不可审查，已整体降级至 §6。

---

## 4. 路线 B：索引与检索

这一路线的开源项目比 A 路线更稀少。原因很直接：**ReFS 的在线枚举接口没有「开源封装」的需求**——Windows 自带 API，写索引的人直接用 FSCTL，不会单独发一个库。

### 4.1 Everything 1.5（闭源，但事实标准）

- **性质**：voidtools 商业产品，1.5 版起原生支持 ReFS。**非开源**，但它是唯一验证过「ReFS 全量索引 + 增量」的成熟实现，必须作为基线写进任何选型文档。
- **机制（作者原话拼出的完整链路）** `[已核实]`：
  1. 首次索引：递归 `GetFileInformationByHandleEx(..., FileIdExtdDirectoryInfo, ...)`，拿 128-bit FileId + 文件名 + 父 FileId，自建树。**没有 MFT 可顺序读，所以慢**。
  2. 增量：订阅 ReFS USN Journal（V3 记录），按 FileId 更新/删除节点。
  3. 空间统计：`Allocation delta` 在 ReFS 上恒为 0，直接忽略。
- **已知缺陷**：Dev Drive 上 USN Journal API 有 bug（2026-04 作者仍在用 workaround）。
- **对本仓库的可迁移结论**：
  - 128-bit FileId 直接做主键是可行的（不必压成 64 位）。
  - 「全量靠目录枚举 + 增量靠 USN」是 ReFS 上唯一可行的架构，与 MFT 方案的本质差别在**首扫成本**。
  - Dev Drive 的 USN 缺陷意味着：面向开发者的场景要有「USN 不可用则退回周期全扫」的降级路径。

### 4.2 wangfu91/UsnParser

- **仓库**：https://github.com/wangfu91/UsnParser （Rust 移植：https://github.com/wangfu91/usn-parser-rs）`[已核实]`
- **解析层次**：USN 记录层（V2 + V3），**不碰磁盘结构**。
- **版本支持**：README 原文「read and monitor the NTFS/ReFS USN change Journal」`[已核实]`。
- **语言/许可/stars/维护**：C#，MIT，23 stars，80 commits，目标框架 .NET 10。
- **能力边界**：读 + 监控；不做索引、不做路径重建（需调用方自己维护 FileId→路径映射）。**这正是 ReFS 上最麻烦的一步**：V3 记录里父 ID 的序号恒为 0，只有 OID，路径必须靠自建映射解。
- **上手成本**：低（NuGet / cargo）；但「拿到记录」≠「拿到路径」，后者是自己要写的部分。

### 4.3 SecurityRonin/usnjrnl-forensic

- **仓库**：https://github.com/SecurityRonin/usnjrnl-forensic `[已核实]`
- **解析层次**：`$UsnJrnl` / Change Journal 文件级解析，含 `refs` 模块。
- **版本支持**：自动识别 ReFS V3 记录；`refs` 模块处理 128-bit File ID。
- **语言/许可/stars/维护**：Rust，Apache-2.0，~31–33 stars，创建 2026-03-02，**状态 ARCHIVED**（作者已归档）。
- **能力边界**：journal-only 路径回卷（rewind）；不做卷结构解析，不做索引。
- **上手成本**：低，但**归档 = 不再修 bug**；只适合当参考实现读，不适合依赖。

### 4.4 Windows Search（非开源，事实基线）

见 §2.2。结论：**不要把 Windows Search 当作 ReFS 的索引后端**。若产品需要「系统级搜索集成」，必须自己做索引，不能假设 SearchIndexer 会覆盖 ReFS 卷。

---

## 5. 明确不支持 ReFS 的「看起来该支持」的项目

这一节是**排除证据**，防止选型时被名字误导。

| 项目 | 实际范围 | 证据 |
|---|---|---|
| `libyal/libfsntfs` | NTFS only | README 全文 0 次提及 ReFS `[已核实]` |
| `dissect.ntfs` (Fox-IT) | NTFS only | 同上；dissect 文档 "advanced/filesystems" 页从不提 ReFS `[已核实]` |
| `dissect.refs` (PyPI) | **占位包** | 描述为 "Placeholder for future Dissect project"，版本 0.0 `[已核实]` |
| `dissect.target` | 无 refs 模块 | 项目列表里没有 `dissect.refs` `[已核实]` |
| `dfvfs` / `plaso` | 无 ReFS | dfvfs README 无 ReFS 字样 `[已核实]` |
| Sleuth Kit (TSK) | 无 ReFS | README 中不存在 `refs` 字符串 `[已核实]` |
| Velociraptor | 仅 NTFS accessor | 文档只暴露 NTFS 访问器/分析节 `[已核实]` |
| `dfir_ntfs` / `AnalyzeMFT` | NTFS only | 名字即范围，未做 ReFS |

**这是本次调研最值得写进决策记录的一条**：主流取证框架（TSK / plaso / dfvfs / dissect / Velociraptor）**没有任何一个**具备 ReFS 支持。任何声称「用 plaso 跑 ReFS 镜像」的方案都是错的。

---

## 6. 未验证候选

以下项目**未**通过核实标准，不计入结论，仅登记备查。

| 项目 | 状态 | 说明 |
|---|---|---|
| `librefs` crate（crates.io） | **源码不可见** | crates.io 元数据齐全：MIT、0.1.0、2026-08-16 发布、246 次下载、9,547 行 / 49 文件、Rust 1.70、features 含 `write`/`sha2`/`lz4`/`zstd`/`integrity`；但 `repository` 指向的 `https://github.com/ReFS-Linux/librefs` **返回 404** `[已核实]`。功能面上它是最贴近「带 usn 模块的 Rust 库」的候选（README 声称含 boot/SUPB/CRC32C+CRC64/btree/container/object/dir/stream/usn/upcase/reparse），但**无法审查源码、无 issue 历史、发布者是个人账号（eWloYW8）单次发布**。若要评估，只能下载 crate tarball 自行审读。 |
| `wxtla` crate（crates.io） | **源码不可审查** | crates.io 元数据真实且完整：`wxtla` 0.3.1、221 次下载、12 个版本、最后发版 2026-04-20、MIT OR Apache-2.0、homepage 指向 `woooo.tech/zh-cn/regressor` `[已核实]`；但 `repository` 字段声明的 `https://github.com/Reverier-Xu/wxtla` **返回 404**，无法审查源码，也无法核实其 ReFS 解析能力描述（原 §3.10 称其覆盖 SUPB/CHKP/B+tree 结构体与 v1/v3 头部分支）。**原 §3.10 因此整体降级到本节。** 若确需评估，只能下载 crate tarball（`cargo download wxtla@0.3.1`）自行审读。 |
| `dfirlabs/refs-specimens` | **不是解析器** | CC-BY-4.0，1 star，3 commits，内容是生成测试镜像的 `.bat` 脚本 `[已核实]`。作为**语料来源**有价值，作为工具无价值。 |
| 各类「ReFS parser」搜索结果 | 噪声 | GitHub 搜 "ReFS parser" 会大量命中 JSON Schema `$ref` 项目，与文件系统无关，已全部排除。 |

---

## 7. 总判与场景建议

### 7.1 一句话总判

**A 路线已可用但无一款「生产级」：`forefst` 覆盖面最广（3.4–3.14 + USN + MLog + 删除恢复），`linux-refs` 是唯一横跨 v1/v3 且能 mount 的 C 实现，`refs-forensic` 工程质量最高但只到结构层；B 路线开源几乎空白，Everything 1.5 是唯一验证过的架构范本，`UsnParser` 只解决「读记录」这一步。**

### 7.2 按场景选型

#### 场景 1：离线镜像取证（最主流）

```
首选：forefst
  → 直接吃 raw/VHDX 镜像，一条命令出 timeline / deleted / usn / mlog
  → docs/ 就是字段级规格，遇到解析失败可对照定位
  → 约束：Python 3.7+、GPL-3.0、不支持直接读物理设备

补充：nvaert1986/linux-refs
  → 需要 mount 成目录树浏览、或需要 v1.x 老卷时用
  → 约束：GPL-2.0 only、项目太新

不要用：TSK / plaso / dfvfs / dissect —— 全都没有 ReFS
```

**验证动作**（在任何结论前先跑）：`fsutil fsinfo refsinfo X:` 确认版本；`fsutil usn queryjournal X:` 确认日志是否存在（默认可能没有）。

#### 场景 2：活系统索引 / 文件搜索（本仓库所属）

```
架构范本：Everything 1.5
  首扫 = GetFileInformationByHandleEx(FileIdExtdDirectoryInfo) 递归
  增量 = ReFS USN Journal (V3)
  主键 = 128-bit FileId，直接存，不压 64 位
  降级 = USN 不可用（Dev Drive 已知 bug）时退回周期全扫

可复用代码：wangfu91/UsnParser（C#，MIT）或 usn-parser-rs
  它只解决「读 V3 记录」；FileId → 路径 的映射必须自己维护
  注意：V3 记录里 ParentFileId 的序号恒为 0，只有 OID

不要假设：Windows Search 会覆盖 ReFS 卷 —— 无官方声明，且机制上依赖 NTFS 通知源
```

**本仓库的具体含义**（呼应 `REFS-RESEARCH.md`）：`src/index.rs` 的 `HashMap<u64, …>` + `(seq << 48) | idx` FRN 编码，在 ReFS 上必须换成 128 位键；`NTFS_ROOT_INDEX`（MFT 记录 5）在 ReFS 上不存在，根是 OID `0x600`；`parse_usn_buffer` 必须按 `RecordLength` 步进并区分 V2/V3，不能按固定 0x40 切。

#### 场景 3：格式逆向 / 自研解析器

```
规格来源（按可信度排序）：
  1. forefst docs/        —— 有实测语料背书，3.4–3.14 逐版本差异齐全
  2. libfsrefs asciidoc   —— 更早、更系统，但停在 v1 认知，无 USN
  3. （原第 3 项 wxtla 已撤下：源码不可审查，见 §6）

代码底座：
  商用/闭源 → SecurityRonin/refs-forensic（Apache-2.0，`refs-core`）
  研究/GPL → openrefs 的 librefs 或 linux-refs
  抄算法   → forefst 的 Python 模块（最易读）

必读避坑点：
  · 旧卷升级后 VBR 报 3.14 但结构是旧的（看 CHKP 标志）
  · 3.11+ 主 $DATA 可内联（<2 KiB），不能再假设非驻留
  · 3.10+ checkpoint 根引用从 104 字节缩到 48 字节
  · 时间戳只有 $SI，没有 $FILE_NAME 副本
```

---

## 8. 未解缺口

按「影响面 × 可解性」排序：

1. **没有任何官方 on-disk 规格**。微软只公开了 API 层。所有结构知识来自逆向 + 语料回归，这意味着**每个新 Windows 版本都可能静默改结构**（3.8 至今无法确认就是例证）。任何自研解析器都必须自带「版本 → 结构分支 + 未知字段容忍」。
2. **主流取证框架零覆盖**。TSK / plaso / dfvfs / dissect / Velociraptor 全都没有 ReFS。这导致「ReFS 镜像」无法进入现有取证流水线，必须外挂 forefst 之类的独立工具，证据链工具化程度低。
3. **Windows 上没有 OSFMount 式的开源只读挂载**。Linux 侧有 `refs-fuse`（openrefs / linux-refs），Windows 侧只能靠商业工具或自研驱动。`refs-forensic` 的 Linux 内核驱动仍是实验性。
4. **v1.x 工具几乎断档**。除 `linux-refs` 与 `pyrefs`（只 1.1）外，没有可靠的 v1 解析器；而 `libfsrefs` 的 v1 代码是 "experimental / Finish library" 状态。老卷（Server 2012 时代）反而比新卷更难处理。
5. **全球无写支持**。所有项目一致只读；`librefs` crate 声明了 `write` feature 但源码不可见，不能计入。这意味着「修复损坏的 ReFS 卷」目前无开源路径。
6. **USN V3 解析未被主流解析器覆盖**。`refs-forensic` 明说 USN 是 later phase；`libfsrefs` 文档 0 提及；`ARIN` 停更于 2020（早于 V3 普及）。真正的一手资料只有 forefst 的 `structures/usn_journal` 与微软 API 文档。
7. **Allocation delta 在 ReFS 上无意义**（Everything 作者明说恒为 0）。任何按「分配大小 vs 逻辑大小」做异常检测的逻辑，在 ReFS 上直接失效——这是个容易被忽略的取证陷阱。

---

## 附录：引用索引

| 主题 | 链接 |
|---|---|
| ReFS 官方概览（含 USN 功能表） | https://learn.microsoft.com/en-us/windows-server/storage/refs/refs-overview |
| `USN_RECORD_V3` | https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ns-winioctl-usn_record_v3 |
| `READ_USN_JOURNAL_DATA_V1` | https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ns-winioctl-read_usn_journal_data_v1 |
| `MFT_ENUM_DATA_V1` | https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/ns-ntifs-mft_enum_data_v1 |
| libfsrefs | https://github.com/libyal/libfsrefs |
| forefst | https://github.com/xbqt/forefst · https://xbpt.gitlab.io/forefst/ |
| linux-refs | https://github.com/nvaert1986/linux-refs |
| openrefs / OpenReFS | https://github.com/unsound/openrefs |
| refs-forensic | https://github.com/SecurityRonin/refs-forensic |
| ReadFS | https://github.com/Forensics-Lab/ReadFS |
| pyrefs | https://github.com/Dafti/pyrefs |
| ARIN | https://github.com/horensic/ARIN |
| wxtla（已降级至 §6） | crates.io `wxtla` 0.3.1 · https://docs.rs/wxtla · 声明的 repository https://github.com/Reverier-Xu/wxtla **404** |
| UsnParser | https://github.com/wangfu91/UsnParser |
| usnjrnl-forensic | https://github.com/SecurityRonin/usnjrnl-forensic |
| refs-specimens | https://github.com/dfirlabs/refs-specimens |
| Everything ReFS 文档 | https://www.voidtools.com/support/everything/refs/ |
