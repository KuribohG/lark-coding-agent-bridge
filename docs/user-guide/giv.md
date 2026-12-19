# giv 用户手册

[手册首页](README.md) · [架构与源码说明 (EN)](../../packages/giv/README.md) · [工作流隔离工作区参考](../workflow-worktrees.md)

`giv` 是一个独立 Rust 工具（`packages/giv`，无 Node/Bridge 运行时依赖），面向**大型单体仓库日常开发**与**高并发多 Agent 协作**。它在一个二进制内提供 CitC 风格 FUSE 瘦工作区、100% Git 兼容的零散落对象存储、透明 `git` wrapper、时间旅行快照、堆叠变更（Stacked CL）、通用增量测试缓存（Universal TAP）与零 sudo 沙箱。

本文档跟随本仓库 `dev` 分支。

---

## 一、核心特性

- **FUSE3 瘦工作区**：秒级创建多个隔离工作区，无 `.git` 目录与 `index.lock` 争用；支持 writeback cache、目录 rename（无 `EXDEV`）、硬链接与稀疏视图。
- **100% Git 兼容的 Pack-Only 存储**：标准 Git SHA-1 对象格式，直接互通 GitLab/GitHub；顺序压缩段 + `GIV2` 索引，全 `pread` 零 `mmap`（避免 3FS/Weka stale-mmap 问题），**0 散落对象**。
- **透明 `git` Wrapper**：工作区内直接用习惯的 `git` 命令；离开工作区或进入嵌套 `.git` 仓库自动透传真实 `git`；Agent 工作区自动拦截变更类 `git` 命令。
- **大仓原生兼容**：支持符号链接、只读 Git 子模块透传（构建产物留本地且不污染父仓）、透明 Git LFS 流式读写与多级 `.gitignore`。
- **自动快照与时间旅行**：危险操作前与空闲时自动拍快照，支持整工作区或按路径局部 `rewind`，并通过隐藏只读 `.giv/` 目录零拷贝浏览历史快照。
- **Stacked CL 与无噪音审查**：稳定 `ChangeId` 贯穿 amend/rebase/land，支持纯内存级联 rebase、栈式合入与自动对齐基底的 interdiff。
- **Universal TAP 与跨节点沙箱执行**：通过 FUSE 读集追踪（Constructive Trace）自动推导依赖，未受影响测试 O(1) 命中缓存；支持 `[[build]]` 门控、Trace 剪枝二分、跨节点 `snap_id` 复现与 Linux Landlock + Seccomp 零 sudo 沙箱。

**平台支持**：Linux（需 `/dev/fuse` 与 `fusermount3`/`fusermount`）支持全部能力，无 `/dev/fuse` 的容器仍可用 `giv exec`/`giv tap`（自动回退 `materialize` 模式）；Windows（Phase 1）支持仓库导入导出、`materialize` 与 `materialize` 模式的 `exec`/`tap`，暂不支持 `giv daemon` 挂载。

---

## 二、安装与 1 分钟上手

编译需要 Rust **≥ 1.93**（`cargo`）：

```bash
# 方式 1：随本仓库构建（产物在 bin/giv 与 bin/giv-shim/git；GIV_BUILD=required|skip 控制开关）
npm run build:native

# 方式 2：单独编译并安装到个人 PATH
cd packages/giv && cargo build --release --offline --locked
install -m 755 target/release/giv ~/.local/bin/giv
```

开启个人日常开发只需三步：

```bash
# 1. 把 giv 的 git wrapper 放进 PATH 最前（giv open 会自动创建/维护该目录）
export PATH="$HOME/.local/share/giv/shim:$PATH"

# 2. 打开任意本地 Git 仓库（零拷贝挂接、导 tags、起后台守护进程、建人类工作区并打印路径）
cd "$(giv open ~/my-repo)"

# 3. 照常使用 git，或秒开第二个并行工作区
git status
giv ws create feat-a --branch feat-a
cd "$(giv ws path feat-a)"
```

默认目录均可通过环境变量覆盖：`GIV_HOME`（默认 `$XDG_DATA_HOME/giv` 或 `~/.local/share/giv`，存仓库数据与 `registry.json`）、`GIV_MOUNT_ROOT`（Linux 默认 `/tmp/giv-mnt-$UID`，避开 Weka 非 root FUSE 挂载限制）、`GIV_SOCK_ROOT`（Linux 默认 `/tmp/giv-ctl-$UID`）。状态目录位于 3FS 等 FUSE 文件系统时，会自动开启 `GIV_LATE_TIMES` 保证构建工具 mtime 一致。

---

## 三、透明 `git` Wrapper（`git` 垫片）

`giv` 工作区内部没有 `.git` 目录。为了让个人习惯、编辑器和脚本无缝工作，`giv` 是 multi-call 二进制：当以 `git`（或 `git.exe`）名字被调用时自动进入垫片逻辑（也可显式执行 `giv git-shim <args...>`）。

### 启用与自动透传

`giv open` 会在 `~/.local/share/giv/shim/` 维护 `git`（Linux 软链，Windows 为 `git.exe` 硬链/副本）。放到 `PATH` 首位后，运行 `git --version` 输出 `git version 2.43.0 (giv-shim)` 即生效。

以下场景会自动**原样透传**给真实 `git`（可用 `GIV_REAL_GIT` 显式指定），不影响普通 Git 仓库：
- 不在 `giv` 工作区内，或向上查找先遇到真实 `.git`（如子目录里测试 `git init` 出的仓库）；
- 设置了 `GIT_DIR` 或传了 `--git-dir`；
- 在工作区**子目录**内执行 `git init` / `git clone`（仅工作区根目录会被拦截）；
- `git ls-remote` 访问外部 URL、本地路径或已配置 `git_remote` 的 `origin`。

### 人类工作区 vs Agent 工作区

| 类别 | 生效范围 | 支持的 `git` 子命令 |
| --- | --- | --- |
| **只读（27 个）** | 所有工作区，毫秒级内存响应 | `rev-parse`、`status`、`diff`、`ls-files`、`log`、`show`、`cat-file`、`ls-tree`、`merge-base`、`rev-list`、`check-ignore`、`symbolic-ref`、`show-ref`、`for-each-ref`、`describe`、`blame`、`config`（只读）、`archive`、`count-objects`、`grep`、`remote`（只读）、`reflog`、`shortlog`、`diff-tree`、`ls-remote`，以及只读 `branch`/`tag` |
| **变更（19 个）** | 仅非只读**人类工作区**（`giv open`/`giv ws create` 默认；或设 `GIV_GIT_SHIM_MODE=human`） | `add`、`commit`（省略 `-m` 依次唤起 `$GIT_EDITOR`/`$VISUAL`/`$EDITOR`/`vi`）、`switch`、`checkout`、`restore`、`reset`、`branch`、`tag`、`stash`、`cherry-pick`、`merge`、`rebase`、`revert`、`clean`、`push`、`pull`、`fetch`、`mv`、`rm` |
| **始终拦截（exit 2）** | 所有工作区 | `worktree`、`gc`、`prune`、`repack`、`update-ref`、`config`/`remote` 写入、根目录 `init`/`clone` |

在 **Agent 工作区**（`--agent` 或工作流 worker）中，所有变更类 `git` 命令均以退出码 `2` 拒绝并提示改用 `giv commit -m` 或 `submit_work`。

**常见差异提醒**：
- 不支持逐块交互参数（`add -p`、`rebase -i`、`checkout -p`）以及 `diff`/`log` 的 `-S`/`-G` pickaxe；`git grep` 使用 Rust 正则。
- 还原单文件请用 `git restore <file>` 或 `git checkout -- <file>`（不带 `--` 的 `git checkout <name>` 会按切分支处理）。
- `git tag` 统一创建轻量标签；`git revert -m` 指定的是提交说明而非 mainline；`git pull`/`fetch` 从关联的本地 `base_git_dir` 同步。
- 后台 `givd` 停止后，普通 `giv` 命令会自动拉起已注册守护进程，但 `git` wrapper 不会（先执行 `giv daemon ensure` 即可）。

---

## 四、多工作区、日常版本控制与大仓适配

```bash
# 多工作区与守护进程管理
giv ws list                                        # 查看全部工作区
giv ws create feat-b --branch feat-b               # 默认人类模式（--agent 建 Agent 模式，--readonly 只读）
giv ws clone feat-b feat-exp [--exclude-ignored]   # 克隆含未提交改动的工作区（Linux 走 FICLONE 写时复制）
giv ws rm feat-exp                                 # 删除工作区
giv daemon status | ensure | stop                  # 查看/拉起/优雅停止后台守护进程

# 同步基线、冲突解决与同步外部 Git
giv sync main --mode keep|merge|reset              # 默认 keep；reset 丢弃已追踪改动但保留未追踪文件与构建目录
giv resolve --list | --ours <p> | --theirs <p>     # 查看/决断合并、变基、cherry-pick、stash 产生的 <<<<<<< 冲突
giv pull [--from-git <path>] [--ref HEAD]          # 从外部 Git 导入并合并
giv push [--to-git <path> | --remote <url>]        # 生成单 Packfile 导出；目标分支前进时自动内存 rebase（绝不 force push）
```

> `giv sync --mode reset` 会保留子模块内的构建目录（如 `target/`），并对内容未变的文件保留 mtime，避免 `ninja`/`make` 误触发全量重编。`giv push` 按 `--remote` → `--to-git` / `base_git_dir` → `git_remote` 选择目标（`git push` 自动导出到 `base_git_dir`，否则推送到 `git_remote`）。

**大仓适配**：
- **稀疏视图**：`giv sparse set src/storage docs -x src/storage/legacy`（支持 `add`/`show`/`clear`，`-x` 排除优先；视图外目录提交时原样保留）。
- **子模块与 LFS**：只读子模块自动透传（修改子模块内已追踪文件会阻止父仓提交，需忽略时加 `giv commit --ignore-submodules`）；根目录 `.gitattributes` 含 `filter=lfs` 时自动流式读写与 SHA-256 存储（当前仅解析根 `.gitattributes`）。
- **路径级合并策略（`.gitattributes`）**：支持在根目录及子目录 `.gitattributes` 中为派生文件、索引或追加型清单配置 `merge=union`（保留双方修改、不插冲突标记，二进制仍报冲突）、`merge=ours`、`merge=theirs` 与 `merge=lww`（按提交时间戳 Last-Write-Wins；同时间戳时 `land`/`rebase`/`cherry-pick`/`stack sync` 优先 `theirs`，分支 `merge` 优先 `ours`），也可用 `-merge`/`!merge` 局部恢复默认冲突检测。规则仅从目标侧（`ours`）加载以防待合入分支绕过冲突检查，自动消解的条目会在输出 `notices` 中记录。
- **准入检查**：`giv check-git <repo>` 预检是否含改写工作区字节的 `.gitattributes` 规则（`eol=crlf`、`ident`、`working-tree-encoding`、非 `lfs` 的 `filter=*`）；必要时可在导入时加 `--skip-admission`。

---

## 五、自动快照、时间旅行与虚拟 `.giv/` 目录

`giv` 在 `sync`/`reset`/`restore`/`clean`/`rewind` 修改脏工作区前自动拍安全快照；人类工作区还会每 **30 秒**空闲防抖自动快照（保留 64 条，设 `GIV_AUTO_SNAP_SECS=0` 可关闭）。

```bash
giv snap --label "before-refactor"        # 手动打快照
giv history -n 20                         # 查看当前工作区快照时间线
giv diff @~2 @~1                          # 对比两次快照（也支持 snap_id / commit）
giv rewind @~1                            # 整工作区回滚（含 base 与脏改动）
giv rewind snap_xxxx -- src/foo.rs        # 按路径局部回滚（保留其他改动与当前 base）
giv op-log -n 20 && giv undo [<op_id>]    # 查看/撤销仓库级引用移动（工作区回退用 giv undo -w <steps>）
```

每个工作区根目录内置隐藏只读目录 `.giv/`（根目录 `ls`/`rg`/`find` 不可见，直接按路径访问）：
- `.giv/base`（基线 OID 与分支）、`.giv/modified`（脏路径列表）、`.giv/status`（JSON 状态摘要）；
- `.giv/snapshots/<snap_id>/...`：零拷贝只读浏览任意已物化快照下的全部文件。

---

## 六、堆叠变更（Stacked CL）与无噪音审查

每次 `giv commit` 绑定稳定的 `ChangeId`（`chg_<16hex>`，写入 `Giv-Change-Id` trailer），跨越 amend、rebase 与 land 保持不变并记录每版修订（`r1`、`r2`…）：

```bash
giv commit -m "part 1: core"                        # 生成 chg_aaa...
giv commit --new --parent chg_aaa... -m "part 2"    # 新开子 CL 挂在 chg_aaa 下
giv stack show                                      # 查看依赖栈拓扑（reparent 可调整父节点）
giv stack sync chg_aaa...                           # 底层修改后，纯内存级联 rebase 全部下游 CL 并同步干净工作区
giv change diff chg_bbb... r1..r2 --stat            # 自动内存对齐基底的 interdiff，消除 rebase 噪音
giv land --stack chg_bbb... --target main           # 自底向上原子合入整条栈（可先 --dry-run）
```

---

## 七、Universal TAP 增量测试与快照沙箱执行

### 1. Universal TAP（`giv tap`）

`giv tap` 在 FUSE 上通过 **Constructive Trace** 自动记录每个测试读过的文件、浅层列举目录（改同目录无关文件不失效）和缺失路径，结合 `<repo>/meta/tap-index.json` 倒排索引让未受影响目标 O(1) 命中缓存（`[CACHED]`），并对 `[[build]]` 校验输入与磁盘输出实现无变化跳过（`[B-SKIP]`）。

在仓库根目录放置 `.giv-tap.toml`（自动按 `.giv-tap.toml`、`.giv-tap.json`、`giv-tap.toml`、`tap.toml`、`.giv/tap.toml`、`.giv/tap.json` 顺序查找，或用 `--config` 指定）：

```toml
[defaults]
jobs = 4
timeout_secs = 300
retries = 0                     # 重试通过记为 flaky_pass
hermetic = true                 # false 不参与缓存与 Trace 剪枝
link_deps = ["node_modules"]    # 软链仓库外 gitignored 依赖，并自动将 .bin 加入 PATH
sandbox = "off"                 # "off" | "env" | "strict"
sandbox_net = "deny"            # "deny" | "allow"（strict 模式生效）

[[build]]                       # 可选前置构建门控（目标用 build = "cpp" 声明依赖）
name = "cpp"
cmd = ["cmake", "--build", "${GIV_TAP_BUILD_DIR}/cpp", "-j"]
outputs = ["${GIV_TAP_BUILD_DIR}/cpp/bin/my_test"]

[[target]]                      # 静态测试目标
name = "typecheck"
cmd = ["tsc", "--noEmit"]
inputs = ["package.json", "tsconfig.json"]
stage = "presubmit"

[[discover]]                    # 自动发现：内置 ctest / pytest / vitest；其他构建/测试工具用 cmd 输出 JSON 数组
name = "unit-py"
preset = "pytest"               # pytest / vitest 支持 by = "file"（默认）或 "case"
args = ["tests/unit"]           # 发现阶段参数；run_args 传给子目标执行命令
stage = "presubmit"
```

通用 `cmd` 发现协议不依赖具体构建工具：命令在目标树的隔离工作区中运行，stdout 返回 `TapTargetSpec` 的 JSON 数组。`name` 是缓存与 Trace 的身份，必须在一次运行中全局唯一；重名会在执行任何目标前直接报错。仓库中的 `packages/giv/contrib/giv-tap-cargo-discover.py` 是一个独立的 Cargo 适配器示例，Cargo 解析留在项目侧，不进入 TAP 核心。目标可通过 `extra_fingerprints` 声明需要纳入命中判断的外部产物。

常用变量占位符：`${GIV_WS_ROOT}`（`cmd`/`cwd`/`env`）、`${GIV_TAP_BUILD_DIR}`（默认 `<repo>/tap-build`）、`${GIV_REPO}`，以及跨机宿主占位符 `${HOST_HOME}`、`${HOST_ENV:NAME}`、`${HOST_ENV:NAME:-fallback}`。

```bash
giv tap                                                    # 脏工作区会自动打快照测试当前未提交改动
giv tap list --stage presubmit                             # 仅列出目标，不构建不执行
giv tap run --stage presubmit --filter "^unit" -j 8 --shard 1/2
giv tap run --sandbox strict --verify-determinism          # 严沙箱 + 同树跑两遍检查 Trace 漂移（[NONDET]）
giv tap affected --from main~5 --to main                   # 查询两次提交间受影响的构建与目标
giv tap suspects --targets unit-py:tests/a.py --good main~20 --bad main
giv tap bisect --good main~20 --bad main --target unit-py:tests/a.py   # Trace 剪枝二分坏提交
giv tap watch --ref main --stage postsubmit --interval-secs 30         # 持续盯盘，失败聚类 + 默认自动二分（可 --auto-revert）
```

### 2. 跨节点快照执行、观测缓存与零 sudo 沙箱（`giv exec` / `giv obs`）

```bash
# 在任意节点复现不可变快照并复用按输入子集哈希的无锁观测缓存（安全用于 3FS/Weka 多机节点）
giv exec --repo /shared/my.giv --snapshot snap_xxxx --mode auto \
  --inputs src/core,Cargo.toml --cache-target unit-core --skip-if-cached -- cargo test -p core

giv obs record --repo /shared/my.giv --snapshot snap_xxxx --target lint --status pass
giv obs query  --repo /shared/my.giv --snapshot snap_xxxx --target lint
```

- **执行模式（`--mode`）**：带 `--daemon-socket` 时复用常驻守护进程（`daemon`）；否则 `auto` 优先起临时只读 FUSE（`fuse`），无 `/dev/fuse` 的容器（如 DSec）自动回退并行物化（`materialize`）。
- **零 sudo 沙箱（`--sandbox`）**：无需 root 和 userns。`env` 清空宿主环境仅放行基础变量与 `--sandbox-pass-env`/`watch_env` 并隔离 `HOME`/`TMPDIR`/`XDG_*`；`strict`（仅 Linux）叠加 **Landlock（v1–v4）** 文件白名单（可加 `--sandbox-ro`/`--sandbox-rw`）与 **Seccomp-BPF** 封禁 IPv4/IPv6（默认 `--sandbox-net deny`，保留 `AF_UNIX` 通信；不支持时直接报错，不静默降级）。

---

## 八、在 Bridge 多 Agent 工作流中使用（`isolation: "giv"`）

```js
const ws = await createWorkspace({ key: 'impl', isolation: 'giv' });
const snap = await snapshotWorkspace({ key: 'snap-1', workspace: ws.id, label: 'review' });
const reviewWs = await createWorkspace({ key: 'review', snapshot: snap.id });
const tapRes = await tapWorkspace({ key: 'tap-1', workspace: ws.id, stage: 'presubmit' });
const checks = await checkWorkspace({ key: 'chk-1', workspace: ws.id, tap: { stage: 'presubmit', sandbox: 'strict' } });
await configureLanding({ key: 'land', tap: { stage: 'presubmit', precheck: true } });
```

- **双套接字隔离**：worker 仅获受限 socket 与 128-bit 令牌（22 个只读/提交 RPC 白名单），`git` 变更命令被拦截；落地车全进程内 `graft` 验证，通过后单 Packfile 导出，TAP 失败时自动基于 `giv tap suspects` 做 Trace 剪枝二分。
- **机器配置**：可在 Bridge `[workflow]` 中设 `giv_repo_directory`（共享存储放 `repo.giv`）与 `wsfs_state_directory`（本地盘放读写层），详见[配置参考](../configuration.md)；运行时支持 `WORKFLOW_GIV_COMMAND`、`WORKFLOW_GIV_SHIM_DIR` 与 `WORKFLOW_GIV_GC_INTERVAL_SECS` / `WORKFLOW_GIV_MAX_RSS_MB` 调优。

---

### 成员提交与构建

成员用 `mv` 移动文件，检查 `giv status` 和 `giv diff` 后直接执行 `giv commit -m "说明"`。提交会自动暂存。成员套接字禁止单独的 `giv add` 和 `giv sync`，同步由工作流处理。连接超时或中断时，重连后先检查 HEAD、最近一条提交和工作区状态，确认上一次未成功再重试。

成员的 HEAD 独立推进，`main` 仍指向导入基线。新版工作流向成员提供 `GIV_WORKSPACE_BASE`，配置落地后还提供 `GIV_LANDING_REF`。预检和列车命令可用 `git merge-base HEAD "$GIV_LANDING_BASE"` 取得本次检查的比较起点。首次落地前结果引用可能尚未创建，基线解析失败时应停止检查并报错。升级时请配套更新 shim 和守护进程。

同一挂载的所有成员共享内核写回队列。每个成员在独占的 `TMPDIR` 下用 `cmake -S . -B "$TMPDIR/build" -G Ninja` 构建。共享临时目录时要再按工作区分目录。大量并发首建可选用[编译缓存启动器](../../packages/giv/README.md#many-builds-on-one-mount)。查看 `giv ctl --control SOCKET stat` 中的 `fuse_io` 可以区分工作区锁等待、打开文件和后端写入或同步的耗时。内核在请求到达守护进程之前的等待需要另行观测。

### 多个工作区共用人类分支

绑定分支的工作区提交时会核对分支头。另一份工作区先提交，或分支被删除时，旧工作区的提交会失败，保留原 HEAD、暂存内容和后续编辑。先检查 `git diff --cached` 和 `git diff`。分支仍存在时可用 `giv sync --mode keep` 同步，检查退出码和冲突清单后再提交。省略目标时，绑定分支的工作区跟随该分支，分离 HEAD 的工作区使用仓库默认引用。创建同名分支或轻量标签默认会失败。

如果错误里有 `published commit` 和提交 ID，说明提交已经发布，但工作区可能还停在旧 HEAD。先用 `git show <提交ID>` 和 `git rev-parse <分支>` 核对结果并保留本地编辑，避免重复提交。升级时配套更新客户端和守护进程，涉及 Git 路径筛选的查询需要第 2 版协议。

工作区新文件名需使用 UTF-8。读取改动文件失败时，状态检查和快照会报错。提交前应结束写入并确认同步成功。遇到写回报错时，先核对并补写受影响的数据。守护进程在内存中保留首次写回错误，直到提交尝试报告该错误。进程重启可能丢失这条提示。

## 九、存储维护与常见问题

```bash
giv stat                                    # 查看守护进程、对象段、缓存与工作区状态
giv compact --control "$CONTROL" --gc --grace-secs 3600 \
  --compact-meta --prune-snapshots-older-than 86400 --keep-snapshots 256
```

优先通过可写守护进程的管理套接字 `$CONTROL` 做在线维护。离线回收前先停掉守护进程，备份仓库和状态目录，再使用 `giv compact --repo "$REPO" --state "$STATE" --gc`。新版离线回收和快照剪枝都要求指定可写守护进程实际使用的状态目录。仓库无法自动识别所有外部状态目录，同一仓库应只配一个持久化可写状态目录。只有确认仓库没有持久工作区时才可使用 `--no-workspaces`。旧版本请先升级再回收。

新版会保留工作区自动快照和仍在挂载的快照。旧版回收已删除的暂存内容需从配套备份恢复。确认要提交当前文件内容后，也可以重新执行 `git add`，这会替换之前暂存的版本。重复执行 `giv init` 会报错，再次导入请用 `giv import-git`。

默认分支改名后，仓库默认引用会跟随更新。若提示改名已发布但工作区更新失败，保留 `$STATE/ref_rename.json`，用同一对仓库和状态目录重启新版守护进程，再核对分支和各工作区的 HEAD。

新版把工作区操作的回执和对应的仓库变更写入同一批日志。即使另一个工作区随后推进了同一分支，重启也只会补完原工作区的更新，不会回退分支。看到 `recovery_required` 时先停止写入，修复存储故障，用原仓库和配套的状态目录重启，再检查 HEAD、分支头、暂存区和本地修改。若提示 `unconfirmed legacy publication`，旧版没有留下足够的发布证据，需人工核对两边历史。不要手动删除恢复文件。守护进程、只读端和离线维护工具应一起升级。

遇到 merge、cherry-pick、revert 冲突或使用 `--no-commit` 时，工作文件、暂存区和相关操作状态会按同一份记录恢复。rebase 因冲突暂停、同步合并冲突、stash 保存与应用、完整和部分 rewind 也采用这一机制。安装中断后，受影响的工作区会拒绝写入。修复存储故障后，用同一版本重启。旧版无法安全重放这些记录。

`git restore`、`giv restore`、`giv resolve` 和用 `git add` 解决冲突也会记录本次选中的改动。预检查发现目录不可写时，工作文件和暂存区保持原样，可以修复权限后重试。开始写入后遇到存储错误，部分文件可能已经改变。若出现 `recovery_required`，按上面的步骤重启后，先用 `git ls-files -u`、`git diff --cached` 和 `git diff` 确认恢复结果。

重放时按需读取单个文件，内存仍受最大文件、对象缓存和路径数量影响。守护进程会检查恢复记录与工作目录的同步结果。实际断电后的数据持久性还取决于底层存储，应保留配套备份。

`stash pop` 发生冲突会保留原条目。无冲突时，工作区改动写完后才按 ID 删除该条目。若操作中断，重启后先检查 `git stash list`、暂存区和工作文件。直接重试可能会弹出下一条。

`giv land` 会将目标分支和本次成功落地的 Change 一起发布，冲突项见返回结果。`giv stack sync` 逐个发布 Change，后续某一步失败时，前面的成功结果仍然有效。若工作区有未提交的改动，同步会保留工作区原状，并在结果中标记 `synced_workspace: false`。重试前先检查各 Change 的版本和对应分支。

`--grace-secs` 为多节点只读 peer 保留切代宽限期；手动运行 `giv daemon` 可配 `--gc-interval-secs`、`--max-rss-mb` 等后台自动维护。离线导入导出/物化命令（`init`、`import-git`、`export-git`、`sync-remote`、`materialize`、`index-history`）均可通过 `giv help <命令>` 查看用法。

| 现象 | 原因与处理 |
| --- | --- |
| Weka 目录挂 FUSE 失败 | Weka 限制非 root 挂载；保持默认 `GIV_MOUNT_ROOT=/tmp/giv-mnt-$UID` 或指向本地盘/tmpfs |
| 容器缺 `/dev/fuse` | `giv exec`/`giv tap` 自动回退 `--mode materialize`；挂载工作区需 `/dev/fuse` 与 `fusermount3` |
| `git commit` 等返回退出码 2 | 当前是 Agent/只读工作区或触及禁令；个人开发用人类工作区（`giv ws create` 默认）或 `GIV_GIT_SHIM_MODE=human` |
| `giv open` 准入报错 | 仓库含 `eol=crlf`/`ident`/`working-tree-encoding`/非 `lfs` filter；运行 `giv check-git <repo>` 定位 |
| 守护进程停后 `git` 连不上 | `git` wrapper 不自动拉起守护进程；先执行 `giv daemon ensure` 或任意 `giv status` |
| 3FS 构建误判 mtime | 确认未关闭 `GIV_LATE_TIMES`（状态目录在 FUSE 上默认自动开启，也可设 `GIV_LATE_TIMES=1`） |
