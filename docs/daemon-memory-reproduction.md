# git-ai daemon 内存问题复现记录

验证基线为 `main` 的 `d98a8ed7d`（git-ai 1.7.8）。实测使用 Windows、Git for Windows 2.55.0.windows.5 和 Rust 1.93.0，以启用 `test-support` 的调试构建运行。各场景使用临时仓库和专用 daemon，测试按顺序执行。

| 已复现的场景 | 实测结果 |
| --- | --- |
| 慢 `post-commit` hook 后积压 | 4 条、12 条分支命令正常返回，Trace2 入口待处理数和序号滞后均为 0，归因队列分别积压 4 条、12 条。两次最老条目年龄为 2,211 ms 和 7,254 ms。释放 hook 并同步后，队列和执行中的任务均归零。 |
| 大文件 amend 的峰值 | 1 MiB 文件使 daemon 峰值工作集从 29.4 MiB 升至 36.3 MiB（+6.9 MiB）。16 MiB 文件使其从 29.4 MiB 升至 126.3 MiB（+96.9 MiB）。两个样本的逐行归因均通过。 |
| 受控 OOM | 同为 16 MiB 文件，在 96 MiB 进程提交内存硬上限下，Git 返回成功，Windows Job 为 daemon 发出进程内存限额事件，daemon 以 `0xc0000409` 退出。在 160 MiB 上限下，amend 和归因都成功，Job 记录的单进程提交内存峰值为 103.67 MiB。 |
| 已删除仓库的 actor 留存 | 同一 daemon 分三批处理并删除 8、16、24 个临时仓库。队列排空并经过定期清理后，仍分别保留 8、16、24 个新增仓库族键。空闲私有内存分别为 5.50、5.98、6.22 MiB，基线为 5.13 MiB。 |

工作集、进程提交内存和空闲私有内存分别按各自的 Windows 指标记录。96 MiB 与 160 MiB 是这次实验的失败点和成功点，精确临界值及实际部署的 OOM 阈值尚未测量。仓库实验确认了跨清理周期的逻辑泄漏，按小时的增长速率尚未测量。

## 手工运行隔离复现

在带 Git、Rust 和任务运行器 `task` 的普通 PowerShell 中，进入包含这些测试的仓库根目录。每条命令只选中一个测试。测试会启动自己的 daemon、使用临时目录，并在结束时回收。OOM 用例仅在 Windows 编译运行。

```powershell
task test "CARGO_TEST_ARGS=--test integration" "TEST_FILTER=daemon_runtime_memory::mem_risk_trace2_commands_accumulate_behind_post_commit_hook" NO_CAPTURE=true "EXTRA_TEST_BINARY_ARGS=--ignored --exact"

task test "CARGO_TEST_ARGS=--test integration" "TEST_FILTER=daemon_runtime_memory::mem_risk_amend_peak_rss_grows_with_blob_size" NO_CAPTURE=true "EXTRA_TEST_BINARY_ARGS=--ignored --exact"

task test "CARGO_TEST_ARGS=--test integration" "TEST_FILTER=daemon_runtime_memory::mem_limit_probe_amend_succeeds_under_process_commit_limit" NO_CAPTURE=true "EXTRA_TEST_BINARY_ARGS=--ignored --exact"

task test "CARGO_TEST_ARGS=--test integration" "TEST_FILTER=daemon_runtime_memory::mem_limit_probe_amend_oom_under_process_commit_limit" NO_CAPTURE=true "EXTRA_TEST_BINARY_ARGS=--ignored --exact"

task test "CARGO_TEST_ARGS=--test integration" "TEST_FILTER=daemon_runtime_memory::mem_limit_probe_deleted_repositories_retain_family_actors" NO_CAPTURE=true "EXTRA_TEST_BINARY_ARGS=--ignored --exact"
```

本次 Windows 环境没有 `task`，实测以 Taskfile 对应的 Cargo 命令运行。没有 `task` 时，可在普通 PowerShell 中以相同方式运行单项验证。把下列 `$probeName` 替换为对应的测试函数名。

```powershell
$probeName = 'mem_risk_trace2_commands_accumulate_behind_post_commit_hook'
$env:CARGO_BUILD_JOBS = '1'
$env:GIT_AI_TEST_SHARED_DAEMON_POOL_SIZE = '1'
cargo test --locked --test integration "daemon_runtime_memory::$probeName" -- --ignored --exact --test-threads 1 --nocapture
```

如果 daemon 启动时提示 `cannot start the daemon inside the Codex sandbox`，用普通 PowerShell 终端运行。测试使用 256 MiB 的配置值启动轮询型看门狗。OOM 用例另外在暂存文件后绑定 Windows Job，限制每个进程与整个测试进程树的提交内存。

### 使用原生命令逐步观察的实验环境

以下原生 Git 命令适合在已安装 git-ai 的一次性 Windows 账号或虚拟机中执行。git-ai 仍从用户配置目录读取配置，因此在日常工作账号中使用上面的 `TestRepo` 命令。若要与测试的额外保护条件一致，在实验账号的 git-ai 配置中设置 `"daemon_memory_limit_mb": 256` 和 `"disable_version_checks": true`。对于第 4 节，后一项会让缩短的定期清理周期跳过版本查询。

在 PowerShell 中新建实验目录，再为 daemon 和真实 Git 指定一组独有的命名管道。按机器上的安装位置调整 `$realGit`。

```powershell
$probeId = 'git-ai-memory-' + [Guid]::NewGuid().ToString('N')
$probeRoot = Join-Path ([IO.Path]::GetTempPath()) $probeId
New-Item -ItemType Directory -Path $probeRoot | Out-Null
$probeRepo = Join-Path $probeRoot 'repo'
$realGit = Join-Path $env:ProgramFiles 'Git/cmd/git.exe'

$env:GIT_AI_DAEMON_HOME = $probeRoot
$env:GIT_AI_DAEMON_CONTROL_SOCKET = "\\.\pipe\$probeId-control"
$env:GIT_AI_DAEMON_TRACE_SOCKET = "\\.\pipe\$probeId-trace"
$env:GIT_TRACE2_EVENT = $env:GIT_AI_DAEMON_TRACE_SOCKET
$env:GIT_AI_LITE_MODE = 'false'
$env:GIT_AI_TRANSCRIPT_SWEEP = 'false'
$env:GIT_AI_TRANSCRIPT_STREAMING = 'false'
$env:GIT_AI_TOKEN_USAGE_METRICS = 'false'
$env:GIT_AI_REWRITE_METRICS_EVENTS = 'false'
$env:GIT_AI_UNTRACED_FIXUP_IGNORE_TEMP_REPOS = 'true'
# 第 4 节在启动 daemon 前取消下一行的注释。
# $env:GIT_AI_DAEMON_UPDATE_CHECK_INTERVAL = '1'

git-ai bg start --retry-secs 20
& $realGit init --quiet $probeRepo
& $realGit -C $probeRepo config user.name 'Memory Probe'
& $realGit -C $probeRepo config user.email 'memory-probe@example.invalid'
$pidFile = Join-Path $probeRoot '.git-ai/internal/daemon/daemon.pid.json'
$daemonPid = (Get-Content -LiteralPath $pidFile -Raw | ConvertFrom-Json).pid
[pscustomobject]@{ ProbeId = $probeId; ProbeRoot = $probeRoot; Repo = $probeRepo; DaemonPid = $daemonPid }
```

第 1 节的第二个终端复用同一组 `$probeId`、`$probeRoot`、`$probeRepo`、`$realGit` 和前四个环境变量赋值。第 2 节的两种大小分别用新实验目录和新 daemon。每次完成后，在设置了专用控制管道的终端执行 `git-ai bg shutdown`。第 3 节使用上方的隔离测试入口绑定硬上限。

## 1. Trace2 下游队列在慢 hook 后积压

### 手工操作

在一个已接入专用测试 daemon 的临时仓库中执行。下列 `$probeRepo` 是这个临时仓库的绝对路径，`$realGit` 指向真实的 Git for Windows 可执行文件。两个终端使用同一个专用 daemon 的 Trace2 和控制管道配置。隔离测试会自动完成同等配置，并通过 [阻塞 hook 助手](../tests/integration/repos/test_repo.rs#L3877) 创建和释放 hook。

先创建基线提交和一个可手工释放的 `post-commit` hook。

```powershell
Set-Location -LiteralPath $probeRepo
Set-Content -LiteralPath 'probe.txt' -Value 'base' -Encoding ascii
& $realGit add -- probe.txt
& $realGit commit -m 'base'
git-ai await --timeout 120

$hookDir = (New-Item -ItemType Directory -Path '.git/memory-probe-hooks').FullName
$env:GIT_AI_MEMORY_PROBE_HOOK_DIR = $hookDir.Replace('\', '/')
$hook = @'
#!/bin/sh
: > "$GIT_AI_MEMORY_PROBE_HOOK_DIR/started"
i=0
while [ ! -f "$GIT_AI_MEMORY_PROBE_HOOK_DIR/release" ] && [ "$i" -lt 900 ]; do
    sleep 0.05
    i=$((i + 1))
done
'@
[IO.File]::WriteAllText((Join-Path $hookDir 'post-commit'), $hook.Replace("`r`n", "`n") + "`n", [Text.UTF8Encoding]::new($false))
Add-Content -LiteralPath 'probe.txt' -Value 'blocked commit' -Encoding ascii
& $realGit add -- probe.txt
& $realGit -c "core.hooksPath=$($env:GIT_AI_MEMORY_PROBE_HOOK_DIR)" commit -m 'commit with a slow hook'
```

在第二个终端确认 `.git/memory-probe-hooks/started` 已出现。先建 4 个分支，再建 8 个分支。每批查看专用 daemon 的状态，直到入口待处理数和序号滞后为 0。测试中的短名 `ingress`、`lag`、`sequencer` 和 `oldest_ms` 分别对应下列字段。

```powershell
Set-Location -LiteralPath $probeRepo
Test-Path -LiteralPath '.git/memory-probe-hooks/started'

$fields = @(
    'trace_payloads_queued', 'trace_ingest_seq_lag', 'sequencer_entries_total',
    'sequencer_oldest_entry_age_ms', 'sequencer_fenced_families', 'effects_inflight_total'
)
1..4 | ForEach-Object { & $realGit branch "memory-probe-$_" }
(git-ai bg status | ConvertFrom-Json).daemon | Select-Object $fields

5..12 | ForEach-Object { & $realGit branch "memory-probe-$_" }
(git-ai bg status | ConvertFrom-Json).daemon | Select-Object $fields

New-Item -ItemType File -Path '.git/memory-probe-hooks/release' | Out-Null
git-ai await --timeout 120
(git-ai bg status | ConvertFrom-Json).daemon | Select-Object $fields
```

### 代码实现缺陷

1. Trace2 ingress 的 MPSC 默认容量为 `16_384` 条，重排序缓冲也检查容量。完成解析的 Git 命令可以离开 ingress 并进入另一层队列，所以入口清空没有限定下游持有的命令数。 [入口容量](../src/daemon.rs#L149) · [入口及重排序](../src/daemon.rs#L4654) · [解析后派发](../src/daemon.rs#L8196)
2. `append_family_sequencer_entry` 直接向仓库族的 `BTreeMap` 插入命令，缺少条数和总字节预算。已经写入 ref、仍在执行 hook 的较早命令可以继续挡住后续任务。保持因果顺序是预期行为，缺陷是等待期间仍可持续积压。 [入队逻辑](../src/daemon.rs#L3840) · [已写 ref 的等待判定](../src/daemon.rs#L4127)
3. drain 先把当时可执行的条目批量搬入本地 `Vec`，再逐项等待命令副作用信号量。信号量把同时执行的命令副作用限制为 2 个，等待执行的已分配对象仍然保留。队列长度归零后还应查看执行中的任务。 [批量移出](../src/daemon.rs#L6041) · [获取信号量](../src/daemon.rs#L6110) · [状态统计](../src/daemon/health.rs#L313)

## 2. 大文件 amend 拉高峰值工作集

### 手工操作

每种文件大小使用一个新启动的专用 daemon 和一个新的临时仓库。使用调试或测试构建复现带 `mock_ai` 的原始样本。先完成小提交，再生成并暂存固定大小的零填充文件。测试选择二进制文件，以减少文本 diff 对内存测量的干扰。

```powershell
Set-Location -LiteralPath $probeRepo
Set-Content -LiteralPath 'probe.txt' -Value 'base' -Encoding ascii
& $realGit add -- probe.txt
& $realGit commit -m 'base'
git-ai await --timeout 120

Add-Content -LiteralPath 'probe.txt' -Value 'AI line' -Encoding ascii
git-ai checkpoint mock_ai probe.txt
git-ai await --timeout 120
& $realGit add -- probe.txt
& $realGit commit -m 'AI edit'
git-ai await --timeout 120

$blobSize = 1MB  # 第二个独立样本改为 16MB
$payload = [IO.File]::Create((Join-Path $probeRepo 'payload.bin'))
try { $payload.SetLength($blobSize) } finally { $payload.Dispose() }
& $realGit add -- payload.bin
git-ai await --timeout 120

$pidFile = Join-Path $env:GIT_AI_DAEMON_HOME '.git-ai/internal/daemon/daemon.pid.json'
$daemonPid = (Get-Content -LiteralPath $pidFile -Raw | ConvertFrom-Json).pid
$before = (Get-Process -Id $daemonPid -ErrorAction Stop).PeakWorkingSet64
& $realGit commit --amend --no-edit
git-ai await --timeout 120
$after = (Get-Process -Id $daemonPid -ErrorAction Stop).PeakWorkingSet64
[pscustomobject]@{ BeforeMiB = $before / 1MB; AfterMiB = $after / 1MB; GrowthMiB = ($after - $before) / 1MB }

& $realGit cat-file -s 'HEAD:payload.bin'
git-ai blame probe.txt
```

用 `cat-file -s` 核对提交中的 blob 大小，用 blame 核对文本中的 AI 行。记录 daemon PID 的峰值工作集。可以用 [样本初始化代码](../tests/integration/daemon_runtime_memory.rs#L273) 和 [峰值断言](../tests/integration/daemon_runtime_memory.rs#L320) 复核流程。

### 代码实现缺陷

1. Trace2 分类出 `CommitAmended` 后，daemon 在副作用阶段进入 amend 归因恢复。恢复将新提交的变更路径、working log 触及路径和初始归因路径合并，并批量构建提交树的文件内容快照。该步骤没有按 blob 或总内容字节设置预算。 [amend 派发](../src/daemon.rs#L7905) · [调用归因恢复](../src/daemon.rs#L7936) · [构建路径集合](../src/authorship/post_commit.rs#L685)
2. 路径解析用 `cat-file --batch-check` 取对象名和类型，未请求对象大小。随后 `cat-file --batch` 的 stdout 通过 `wait_with_output()` 整批进内存。解析又为每个 blob 创建拥有内容的 `String`，在解析时与原始 stdout 同时存活。 [批量路径解析](../src/git/repository.rs#L3057) · [读取并解析 blob](../src/git/authorship_traversal.rs#L93) · [完整 stdout 缓冲](../src/git/repository.rs#L3025)
3. 对象内容再按路径克隆，随后提交快照又克隆路径内容。即使 Git 请求按 OID 去重，内容仍可能在不同阶段被多份持有。 [按路径克隆](../src/git/repository.rs#L3107) · [提交快照克隆](../src/authorship/post_commit.rs#L589)

峰值来自实际进程测量。源码确认了整批缓冲和多次克隆，实验未对每处分配分别做堆采样。

## 3. 在进程硬上限下复现 OOM

### 手工操作

运行前文两个 Windows OOM 测试命令，分别选择 `mem_limit_probe_amend_succeeds_under_process_commit_limit` 与 `mem_limit_probe_amend_oom_under_process_commit_limit`。先运行 160 MiB 成功对照，再运行 96 MiB 失败样本。两项都使用上一节的 16 MiB 样本和相同的原生 Git 命令。

1. 测试在 `git add -- payload.bin` 和同步完成后读取专用 daemon PID，再将其加入独立的 Windows Job。每进程限制分别为 160 MiB 和 96 MiB，整个 Job 的限制为对应值的两倍。
2. 执行 `git commit --amend --no-edit`。测试先检查 Git 退出成功，再分别检查成功组的逐行归因，或失败组的 daemon 退出及 Job 内存限额事件。实际失败组 stderr 为空，归因依据是 Windows 针对 daemon PID 报告的限额事件。
3. 核对输出。失败样本记录了 `96 MiB cap: Git succeeded, daemon exit=0xc0000409, Windows Job process memory limit event=true`。成功样本记录了 `160 MiB cap: amend and attribution succeeded`。 [测试入口及断言](../tests/integration/daemon_runtime_memory.rs#L332) · [Windows Job 与事件收集](../tests/integration/repos/test_repo.rs#L111)

### 代码实现缺陷

1. 本场景与上一节共用一次性物化 blob 的路径。分配前缺少针对 Git 输出、单个 blob 或全部快照内容的字节预算，当前剩余额度不足时，daemon 可以在 Git 已写入提交后因分配失败退出。 [快照读取](../src/authorship/post_commit.rs#L589) · [全量 Git 输出](../src/git/repository.rs#L3025)
2. `daemon_memory_limit_mb` 默认缺省。配置后，watchdog 约每秒轮询峰值 RSS，到配置值的 85% 时直接中止进程。该机制发生在分配之后，无法为下一次分配预留空间。这次 OOM 由 Windows Job 的硬上限触发。 [配置读取](../src/config.rs#L1260) · [阈值与轮询](../src/daemon/memory_watchdog.rs#L11) · [退出逻辑](../src/daemon/memory_watchdog.rs#L64)

## 4. 重复创建和删除仓库后 actor 仍留存

### 手工操作

运行 `mem_limit_probe_deleted_repositories_retain_family_actors`。整个测试只启动一个 daemon。启用 `untraced_fixup_ignore_temp_repos` 后，临时仓库仍经过正常 Trace2 路径，但不会进入 untraced fixup 的持久仓库列表。测试将 daemon 的定期清理间隔调到 1 秒并关闭版本检查，每次删除后等待 3 秒。

对已配置等价选项的专用测试 daemon，可以手动执行以下步骤。 `$probeRoot` 是 OS 临时目录下新建的专用实验目录，`$daemonPid` 是该专用 daemon 的 PID。取样使用现有本地控制管道的 `fixup.scan` 请求。

```powershell
function Get-ProbeFixupScan {
    $pipeName = $env:GIT_AI_DAEMON_CONTROL_SOCKET.Substring('\\.\pipe\'.Length)
    $pipe = [IO.Pipes.NamedPipeClientStream]::new('.', $pipeName, [IO.Pipes.PipeDirection]::InOut)
    try {
        $pipe.Connect(5000)
        $utf8 = [Text.UTF8Encoding]::new($false)
        $writer = [IO.StreamWriter]::new($pipe, $utf8, 1024, $true)
        $reader = [IO.StreamReader]::new($pipe, $utf8, $false, 1024, $true)
        try {
            $writer.NewLine = "`n"
            $writer.WriteLine('{"method":"fixup.scan","params":{"repo_working_dir":null}}')
            $writer.Flush()
            $result = $reader.ReadLine() | ConvertFrom-Json
            if (-not $result.ok) { throw $result.error }
            $result.data
        } finally {
            $reader.Dispose()
            $writer.Dispose()
        }
    } finally {
        $pipe.Dispose()
    }
}

$baseline = (Get-ProbeFixupScan).ignored
$rootFull = (Resolve-Path -LiteralPath $probeRoot).ProviderPath.TrimEnd('\') + '\'
1..3 | ForEach-Object {
    $batch = $_
    $paths = @(1..8 | ForEach-Object {
        $scratch = Join-Path $rootFull "scratch-$batch-$_"
        & $realGit init --quiet $scratch
        if ($LASTEXITCODE -ne 0) { throw "git init 失败: $scratch" }
        $scratch
    })
    git-ai await --timeout 120
    foreach ($scratch in $paths) {
        $fullPath = (Resolve-Path -LiteralPath $scratch).ProviderPath
        if (-not $fullPath.StartsWith($rootFull, [StringComparison]::OrdinalIgnoreCase)) {
            throw "路径不在实验目录中: $fullPath"
        }
        Remove-Item -LiteralPath $fullPath -Recurse -Force
    }
    Start-Sleep -Seconds 3
    $status = (git-ai bg status | ConvertFrom-Json).daemon
    $scan = Get-ProbeFixupScan
    [pscustomobject]@{
        Deleted = 8 * $batch
        ExtraFamilyKeys = $scan.ignored - $baseline
        KnownRepoFamilies = $status.known_repo_families
        SequencerEntries = $status.sequencer_entries_total
        EffectsInFlight = $status.effects_inflight_total
        PrivateMiB = (Get-Process -Id $daemonPid -ErrorAction Stop).PrivateMemorySize64 / 1MB
    }
}
```

实测的三批中，`known_repo_families`、下游队列和执行中任务均为 0，`ignored` 相对基线却依次增加 8、16、24。全局 fixup 从内存 actor 键与持久列表的并集取样，而这些临时仓库被排除在持久列表之外。这个计数能区分 actor 留存与单纯的分配器缓存。 [留存测试](../tests/integration/daemon_runtime_memory.rs#L401) · [临时仓库过滤](../src/daemon/untraced_fixup_ignore.rs#L1)

### 代码实现缺陷

1. `Coordinator::get_or_create_family_actor` 按仓库族键把 actor handle 插入 `families`。仓库删除后，注册表没有退役或淘汰路径。只要注册表继续持有发送端，actor 就继续等待消息，同时持有 refs、worktree 状态、watermarks 和 `RefCursor`。 [actor 注册](../src/daemon/coordinator.rs#L99) · [actor 常驻状态](../src/daemon/family_actor.rs#L128)
2. `gc_stale_family_state` 清理部分空闲映射和锁，定期更新检查循环会调用它，但它没有清理 `Coordinator.families`。SQLite 仓库族存储的数量和过期清理也只覆盖持久记录。 [daemon GC](../src/daemon.rs#L3729) · [定期调用](../src/daemon.rs#L10564) · [持久仓库清理](../src/daemon/repo_family_store.rs#L326)
3. 全局 fixup 依然能通过 `family_keys()` 取得这些已不存在的仓库族键。它可以过滤临时路径或记录路径消失，但这些操作没有通知 actor 注册表退役。 [actor 键枚举](../src/daemon/coordinator.rs#L74) · [全局 fixup 处理](../src/daemon.rs#L5755)
