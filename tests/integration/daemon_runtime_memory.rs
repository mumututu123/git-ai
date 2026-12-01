use crate::repos::test_file::ExpectedLineExt;
#[cfg(windows)]
use crate::repos::test_repo::TestDaemonJob;
use crate::repos::test_repo::{BlockedTracedGit, TestRepo};
use git_ai::daemon::{DaemonConfig, read_daemon_pid};
use std::fs;
use std::time::{Duration, Instant};

fn runtime_build_count(path: &std::path::Path) -> usize {
    fs::read_to_string(path).unwrap_or_default().lines().count()
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn daemon_limits_glibc_allocator_arenas() {
    let temp = tempfile::tempdir().unwrap();
    let allocator_policy_log = temp.path().join("allocator-policy.log");
    let _repo = TestRepo::new_with_daemon_env(&[
        (
            "GIT_AI_TEST_ALLOCATOR_POLICY_LOG",
            allocator_policy_log.to_str().unwrap(),
        ),
        ("MALLOC_ARENA_MAX", "2"),
    ]);

    assert_eq!(
        fs::read_to_string(&allocator_policy_log).unwrap_or_default(),
        "arena_max=2\n",
        "the long-lived daemon must constrain glibc arena retention before starting worker threads"
    );
}

#[test]
fn bounded_helper_pool_sustains_multifile_checkpoint_throughput() {
    const FILE_COUNT: usize = 12;
    const FILE_WORK_MILLIS: u64 = 200;
    const MIN_FILES_PER_SECOND: f64 = 10.0;

    let file_work_millis = FILE_WORK_MILLIS.to_string();
    let repo = TestRepo::new_with_daemon_env(&[(
        "GIT_AI_TEST_CHECKPOINT_FILE_DELAY_MS",
        file_work_millis.as_str(),
    )]);
    let filenames: Vec<_> = (0..FILE_COUNT)
        .map(|index| format!("throughput-{index}.txt"))
        .collect();

    for filename in &filenames {
        fs::write(repo.path().join(filename), "base\n").unwrap();
    }
    repo.stage_all_and_commit("throughput base").unwrap();
    for filename in &filenames {
        repo.filename(filename)
            .assert_committed_lines(lines!["base".unattributed_human()]);
    }

    for (index, filename) in filenames.iter().enumerate() {
        fs::write(
            repo.path().join(filename),
            format!("base\nAI throughput line {index}\n"),
        )
        .unwrap();
    }
    let mut checkpoint_args = vec!["checkpoint", "mock_ai"];
    checkpoint_args.extend(filenames.iter().map(String::as_str));

    let started = Instant::now();
    repo.git_ai(&checkpoint_args).unwrap();
    repo.sync_daemon();
    let elapsed = started.elapsed();
    let files_per_second = FILE_COUNT as f64 / elapsed.as_secs_f64();
    eprintln!(
        "bounded helper checkpoint throughput: {files_per_second:.1} files/s \
         ({FILE_COUNT} files in {elapsed:?})"
    );

    assert!(
        elapsed >= Duration::from_millis(FILE_WORK_MILLIS),
        "the injected per-file work was not exercised; elapsed={elapsed:?}"
    );
    assert!(
        files_per_second >= MIN_FILES_PER_SECOND,
        "bounded helper pool checkpoint throughput regressed: {files_per_second:.1} files/s \
         ({FILE_COUNT} files in {elapsed:?}, minimum {MIN_FILES_PER_SECOND:.1} files/s)"
    );

    repo.stage_all_and_commit("throughput checkpoint").unwrap();
    for (index, filename) in filenames.iter().enumerate() {
        repo.filename(filename).assert_committed_lines(lines![
            "base".unattributed_human(),
            format!("AI throughput line {index}").ai(),
        ]);
    }
}

#[test]
fn repeated_agent_commits_reuse_the_daemon_helper_runtime() {
    let temp = tempfile::tempdir().unwrap();
    let runtime_build_log = temp.path().join("runtime-builds.log");
    let repo = TestRepo::new_with_daemon_env(&[(
        "GIT_AI_TEST_TOKIO_RUNTIME_BUILD_LOG",
        runtime_build_log.to_str().unwrap(),
    )]);
    let path = repo.path().join("crew-state.txt");

    fs::write(&path, "base\n").unwrap();
    repo.stage_all_and_commit("base").unwrap();
    let mut file = repo.filename("crew-state.txt");
    file.assert_committed_lines(lines!["base".unattributed_human()]);

    let runtime_builds_before_agent_commits = runtime_build_count(&runtime_build_log);
    let mut expected = vec!["base".unattributed_human()];
    let mut contents = String::from("base\n");

    for index in 0..3 {
        repo.git_ai(&["checkpoint", "human", "crew-state.txt"])
            .unwrap();
        let line = format!("agent state {index}");
        contents.push_str(&line);
        contents.push('\n');
        fs::write(&path, &contents).unwrap();
        repo.git_ai(&["checkpoint", "mock_ai", "crew-state.txt"])
            .unwrap();
        repo.stage_all_and_commit(&format!("agent state {index}"))
            .unwrap();

        expected.push(line.ai());
        file.assert_committed_lines(expected.clone());
    }

    let helper_runtimes_built =
        runtime_build_count(&runtime_build_log) - runtime_builds_before_agent_commits;
    assert!(
        helper_runtimes_built <= 1,
        "the daemon must reuse one bounded helper runtime across commits; built {helper_runtimes_built}"
    );
}

#[cfg(any(windows, target_os = "linux"))]
const MIB: u64 = 1024 * 1024;
const MEMORY_PROBE_DAEMON_ENV: &[(&str, &str)] = &[
    (
        "GIT_AI_TEST_CONFIG_PATCH",
        r#"{"daemon_memory_limit_mb":256,"disable_version_checks":true}"#,
    ),
    ("GIT_AI_LITE_MODE", "false"),
    ("GIT_AI_TRANSCRIPT_SWEEP", "false"),
    ("GIT_AI_TRANSCRIPT_STREAMING", "false"),
    ("GIT_AI_TOKEN_USAGE_METRICS", "false"),
    ("GIT_AI_REWRITE_METRICS_EVENTS", "false"),
];

fn await_daemon_status(
    repo: &TestRepo,
    matches: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let status = repo.daemon_status();
        if status["snapshot_partial"] == false && matches(&status) {
            return status;
        }
        assert!(Instant::now() < deadline, "last daemon status: {status}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
#[ignore = "manual memory probe using a bounded burst of real Git commands"]
fn mem_risk_trace2_commands_accumulate_behind_post_commit_hook() {
    let repo = TestRepo::new_with_daemon_env(MEMORY_PROBE_DAEMON_ENV);
    let path = repo.path().join("probe.txt");
    fs::write(&path, "base\n").unwrap();
    repo.stage_all_and_commit("base").unwrap();
    let mut file = repo.filename("probe.txt");
    file.assert_committed_lines(lines!["base".unattributed_human()]);

    fs::write(&path, "base\nblocked commit\n").unwrap();
    repo.git(&["add", "probe.txt"]).unwrap();
    repo.sync_daemon();
    let mut blocked = BlockedTracedGit::spawn_commit_blocked_in(
        &repo,
        repo.path(),
        "post-commit",
        "memory-probe",
        "commit with a slow hook",
    );
    await_daemon_status(&repo, |status| status["trace_roots_written"] == 1);

    let mut previous = 0;
    for expected in [4, 12] {
        for index in previous..expected {
            repo.git_without_test_sync_for_test(&["branch", &format!("memory-probe-{index}")], &[])
                .unwrap();
        }
        let captured = await_daemon_status(&repo, |status| {
            status["trace_payloads_queued"] == 0
                && status["trace_ingest_seq_lag"] == 0
                && status["sequencer_entries_total"] == expected
                && status["sequencer_fenced_families"] == 1
        });
        eprintln!(
            "{expected} branches: ingress={}, lag={}, sequencer={}, oldest_ms={}",
            captured["trace_payloads_queued"],
            captured["trace_ingest_seq_lag"],
            captured["sequencer_entries_total"],
            captured["sequencer_oldest_entry_age_ms"]
        );
        assert!(blocked.is_running());
        previous = expected;
    }

    blocked.release();
    repo.sync_daemon();
    await_daemon_status(&repo, |status| {
        status["trace_roots_open_mutating"] == 0
            && status["sequencer_entries_total"] == 0
            && status["effects_inflight_total"] == 0
            && status["side_effect_errors_total"] == 0
    });
    eprintln!("after releasing the hook: sequencer=0, inflight=0");
    file.assert_committed_lines(lines![
        "base".unattributed_human(),
        "blocked commit".unattributed_human(),
    ]);
}

#[cfg(windows)]
fn peak_rss_bytes(pid: u32) -> u64 {
    process_memory_bytes(pid, "PeakWorkingSet64")
}

#[cfg(windows)]
fn process_memory_bytes(pid: u32, counter: &str) -> u64 {
    let output = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("(Get-Process -Id {pid} -ErrorAction Stop).{counter}"),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[cfg(target_os = "linux")]
fn peak_rss_bytes(pid: u32) -> u64 {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let high_water_mark = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .unwrap();
    high_water_mark
        .split_whitespace()
        .next()
        .unwrap()
        .parse::<u64>()
        .unwrap()
        * 1024
}

#[cfg(any(windows, target_os = "linux"))]
fn stage_amend_probe_payload(repo: &TestRepo, payload_size: u64) {
    let path = repo.path().join("probe.txt");
    fs::write(&path, "base\n").unwrap();
    repo.stage_all_and_commit("base").unwrap();
    let mut file = repo.filename("probe.txt");
    file.assert_committed_lines(lines!["base".unattributed_human()]);

    fs::write(&path, "base\nAI line\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "probe.txt"])
        .unwrap();
    repo.stage_all_and_commit("AI edit").unwrap();
    file.assert_committed_lines(lines!["base".unattributed_human(), "AI line".ai()]);

    // Git treats NUL-filled data as binary, so its text diff doesn't dominate
    // the peak. Keep the source file fixed-size without a large test allocation.
    fs::File::create(repo.path().join("payload.bin"))
        .unwrap()
        .set_len(payload_size)
        .unwrap();
    repo.git(&["add", "payload.bin"]).unwrap();
    repo.sync_daemon();
}

#[cfg(any(windows, target_os = "linux"))]
fn amend_peak_rss_growth(payload_size: u64) -> u64 {
    let repo = TestRepo::new_with_daemon_env(MEMORY_PROBE_DAEMON_ENV);
    stage_amend_probe_payload(&repo, payload_size);
    let pid = read_daemon_pid(&DaemonConfig::from_home(&repo.daemon_home_path())).unwrap();
    let before = peak_rss_bytes(pid);
    repo.git(&["commit", "--amend", "--no-edit"]).unwrap();
    repo.sync_daemon();
    let after = peak_rss_bytes(pid);
    eprintln!(
        "amend payload={} bytes, daemon peak RSS before={before}, after={after}, growth={}",
        payload_size,
        after - before
    );
    let committed_size = repo.git(&["cat-file", "-s", "HEAD:payload.bin"]).unwrap();
    assert_eq!(committed_size.trim().parse::<u64>().unwrap(), payload_size);
    repo.filename("probe.txt")
        .assert_committed_lines(lines!["base".unattributed_human(), "AI line".ai()]);
    after - before
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
#[ignore = "manual peak-RSS comparison using 1 MiB and 16 MiB Git blobs"]
fn mem_risk_amend_peak_rss_grows_with_blob_size() {
    let small = amend_peak_rss_growth(MIB);
    let large = amend_peak_rss_growth(16 * MIB);
    assert!(
        large >= small + 8 * MIB,
        "expected a measurable input-dependent increase, got {small} vs {large} bytes"
    );
}

#[cfg(windows)]
#[test]
#[ignore = "manual OOM probe, isolated with Windows Job Object memory limits"]
fn mem_limit_probe_amend_oom_under_process_commit_limit() {
    amend_with_process_commit_limit(96, true);
}

#[cfg(windows)]
#[test]
#[ignore = "control for the manual OOM probe using the same amend input"]
fn mem_limit_probe_amend_succeeds_under_process_commit_limit() {
    amend_with_process_commit_limit(160, false);
}

#[cfg(windows)]
fn amend_with_process_commit_limit(limit_mib: u64, expect_oom: bool) {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{STATUS_NO_MEMORY, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        WaitForSingleObject,
    };

    let repo = TestRepo::new_with_daemon_env(MEMORY_PROBE_DAEMON_ENV);
    stage_amend_probe_payload(&repo, 16 * MIB);
    let pid = read_daemon_pid(&DaemonConfig::from_home(&repo.daemon_home_path())).unwrap();
    let process = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    assert!(!process.is_null(), "open isolated daemon process {pid}");
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    let job = TestDaemonJob::limit_daemon_memory(pid, (limit_mib * MIB) as usize);

    // A shell running Git only waits for Git itself. This keeps the
    // harness from failing early on the daemon exit we intend to measure.
    repo.git_without_test_sync_for_test(&["commit", "--amend", "--no-edit"], &[])
        .unwrap();
    if expect_oom {
        let wait = unsafe { WaitForSingleObject(process.as_raw_handle(), 60_000) };
        let stderr = repo.daemon_stderr_contents();
        assert_eq!(wait, WAIT_OBJECT_0, "daemon did not exit: {stderr}");
        let mut exit_code = 0;
        let ok = unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut exit_code) };
        assert_ne!(ok, 0, "read daemon exit code");
        assert_ne!(exit_code, 0);
        let limit_hit = job.process_memory_limit_hit(pid);
        eprintln!(
            "{limit_mib} MiB cap: Git succeeded, daemon exit={exit_code:#010x}, Windows Job process memory limit event={limit_hit}"
        );
        assert!(
            limit_hit || exit_code == STATUS_NO_MEMORY as u32,
            "no Windows evidence of a denied allocation, daemon stderr: {stderr}"
        );
    } else {
        repo.sync_daemon();
        repo.filename("probe.txt")
            .assert_committed_lines(lines!["base".unattributed_human(), "AI line".ai()]);
        eprintln!("{limit_mib} MiB cap: amend and attribution succeeded");
    }
    eprintln!(
        "job peak process commit={} bytes",
        job.peak_process_memory()
    );
    drop(repo);
}

#[test]
#[ignore = "manual actor retention probe using 24 temporary repositories"]
fn mem_limit_probe_deleted_repositories_retain_family_actors() {
    let daemon_env = [
        MEMORY_PROBE_DAEMON_ENV,
        &[
            ("GIT_AI_UNTRACED_FIXUP_IGNORE_TEMP_REPOS", "true"),
            ("GIT_AI_DAEMON_UPDATE_CHECK_INTERVAL", "1"),
        ],
    ]
    .concat();
    let repo = TestRepo::new_with_daemon_env(&daemon_env);
    let config = DaemonConfig::from_home(&repo.daemon_home_path());
    let pid = read_daemon_pid(&config).unwrap();
    repo.sync_daemon();
    let baseline = repo.request_untraced_fixup_scan_all()["ignored"]
        .as_u64()
        .unwrap();
    #[cfg(windows)]
    eprintln!(
        "baseline private bytes={}",
        process_memory_bytes(pid, "PrivateMemorySize64")
    );

    for removed in [8, 16, 24] {
        let mut scratch_repos = Vec::new();
        for _ in 0..8 {
            let scratch = tempfile::tempdir().unwrap();
            repo.git_without_test_sync_for_test(&["init", scratch.path().to_str().unwrap()], &[])
                .unwrap();
            scratch_repos.push(scratch);
        }
        repo.sync_daemon();
        for scratch in scratch_repos {
            scratch.close().unwrap();
        }

        // Allow several of the configured one-second daemon GC ticks.
        std::thread::sleep(Duration::from_secs(3));
        let status = await_daemon_status(&repo, |status| {
            status["trace_ingest_seq_lag"] == 0
                && status["sequencer_entries_total"] == 0
                && status["effects_inflight_total"] == 0
        });
        assert_eq!(status["known_repo_families"], 0);
        let scan = repo.request_untraced_fixup_scan_all();
        assert_eq!(scan["ignored"], baseline + removed, "{scan}");
        assert_eq!(scan["families"], 0, "{scan}");
        eprintln!(
            "{removed} deleted repositories, {} retained family keys above baseline",
            scan["ignored"].as_u64().unwrap() - baseline
        );
        #[cfg(windows)]
        eprintln!(
            "idle private bytes={}",
            process_memory_bytes(pid, "PrivateMemorySize64")
        );
    }
    assert_eq!(read_daemon_pid(&config).unwrap(), pid);
}
