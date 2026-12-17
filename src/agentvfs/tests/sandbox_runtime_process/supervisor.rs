use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use agentvfs::sandbox_runtime::FcProcessIdentity;
use agentvfs::sandbox_runtime_process::{
    observe_process, process_identity, ExitInfo, ProcessError, ProcessExit, ProcessObservation,
    ProcessSpec, ProcessSupervisor, ReadyPolicy, StdioSpec, StopPolicy,
};

use crate::common::{
    assert_leak_free, output_spec, proc_state_char, process_group_alive, serial_guard, shell_spec,
    snapshot_process, test_root, wait_until, write_utf8_file, TestDir,
};

#[test]
fn start_ready_stop_reaps_without_leaks() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("ready");
    let ready_file = dir.join("ready");
    let log_file = dir.join("stdout.log");
    let script = dir.write_script("ready.sh", ": > \"$READY_FILE\"\nexec sleep 300");
    let spec = shell_spec(&script)
        .env("READY_FILE", ready_file.as_os_str())
        .stdout(output_spec(&log_file));
    let mut supervisor = ProcessSupervisor::new();
    let handle = supervisor.spawn(&spec).expect("spawn ready script");
    assert_eq!(supervisor.live_count(), 1);
    assert!(handle.identity.is_valid());

    let ready_file_probe = ready_file.clone();
    let handle_probe = handle;
    let ready = supervisor
        .wait_ready_with(handle, &ReadyPolicy::new(5_000, "ready"), move |seen| {
            assert_eq!(*seen, handle_probe);
            ready_file_probe.exists()
        })
        .expect("process becomes ready before deadline");
    assert!(ready.waited_ms < 5_000);
    assert!(ready.attempts >= 1);
    match observe_process(&handle.identity).expect("observe") {
        ProcessObservation::Running { identity } => assert_eq!(identity, handle.identity),
        other => panic!("expected running process, got {other:?}"),
    }

    let outcome = supervisor
        .stop(
            handle,
            &StopPolicy::default()
                .with_term_grace_ms(2_000)
                .with_kill_grace_ms(2_000),
        )
        .expect("stop process");
    assert!(!outcome.already_exited);
    assert!(outcome.term_signal_sent);
    assert!(!outcome.kill_signal_sent);
    assert!(!outcome.escalated);
    assert_eq!(outcome.exit.signal, Some(libc::SIGTERM));
    assert!(!outcome.exit.success());
    assert_eq!(outcome.exit.status_code(), 128 + libc::SIGTERM);

    assert_eq!(supervisor.live_count(), 0);
    assert!(supervisor.is_completed(handle));
    assert_eq!(supervisor.exit_status(handle), Some(outcome.exit));
    assert_eq!(
        supervisor.reap(handle).expect("idempotent reap"),
        Some(outcome.exit)
    );
    assert!(supervisor
        .reap_exited()
        .expect("empty reaper pass")
        .is_empty());

    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity],
        &[handle.identity.pid],
    );
    assert!(log_file.exists());
    assert!(ready_file.exists());
    drop(supervisor);
}

#[test]
fn stop_escalates_to_sigkill_for_term_ignoring_process() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("escalate");
    let ready_file = dir.join("ready");
    let script = dir.write_script(
        "ignore_term.sh",
        "trap '' TERM\n: > \"$READY_FILE\"\nwhile :; do sleep 1; done",
    );
    let spec = shell_spec(&script).env("READY_FILE", ready_file.as_os_str());
    let mut supervisor = ProcessSupervisor::new();
    let handle = supervisor.spawn(&spec).expect("spawn ignore-term script");
    let ready_probe = ready_file.clone();
    supervisor
        .wait_ready(handle, &ReadyPolicy::new(5_000, "ready"), move || {
            ready_probe.exists()
        })
        .expect("ready");

    let started = Instant::now();
    let outcome = supervisor
        .stop(
            handle,
            &StopPolicy::default()
                .with_term_grace_ms(150)
                .with_kill_grace_ms(3_000),
        )
        .expect("stop escalates");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(120),
        "term grace was skipped: {elapsed:?}"
    );
    assert!(!outcome.already_exited);
    assert!(outcome.term_signal_sent);
    assert!(outcome.kill_signal_sent);
    assert!(outcome.escalated);
    assert_eq!(outcome.exit.signal, Some(libc::SIGKILL));
    assert_eq!(outcome.exit.status_code(), 128 + libc::SIGKILL);
    assert_eq!(supervisor.live_count(), 0);

    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity],
        &[handle.identity.pid],
    );
}

#[test]
fn stop_terminates_process_group_tree() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("tree");
    let ready_file = dir.join("ready");
    let child_pid_file = dir.join("child.pid");
    let script = dir.write_script(
        "tree.sh",
        "sh -c 'echo $$ > \"$CHILD_PID_FILE\"; exec sleep 300' &\n\
while [ ! -s \"$CHILD_PID_FILE\" ]; do sleep 0.01; done\n\
: > \"$READY_FILE\"\nwait",
    );
    let spec = shell_spec(&script)
        .env("READY_FILE", ready_file.as_os_str())
        .env("CHILD_PID_FILE", child_pid_file.as_os_str());
    let mut supervisor = ProcessSupervisor::new();
    let handle = supervisor.spawn(&spec).expect("spawn tree script");
    let ready_probe = ready_file.clone();
    supervisor
        .wait_ready(handle, &ReadyPolicy::new(5_000, "ready"), move || {
            ready_probe.exists()
        })
        .expect("ready");
    let child_pid: u32 = std::fs::read_to_string(&child_pid_file)
        .expect("read child pid")
        .trim()
        .parse()
        .expect("parse child pid");
    assert_ne!(child_pid, handle.identity.pid);
    let child_identity = process_identity(child_pid).expect("child identity");
    assert!(matches!(
        observe_process(&child_identity).expect("observe child"),
        ProcessObservation::Running { .. } | ProcessObservation::Zombie { .. }
    ));

    let outcome = supervisor
        .stop(
            handle,
            &StopPolicy::default()
                .with_term_grace_ms(1_000)
                .with_kill_grace_ms(2_000),
        )
        .expect("stop tree");
    assert!(!outcome.already_exited);
    assert!(outcome.term_signal_sent);
    assert!(
        !outcome.escalated,
        "default TERM should terminate the group"
    );

    assert!(
        wait_until(Duration::from_secs(3), || matches!(
            observe_process(&child_identity).expect("observe child"),
            ProcessObservation::Gone | ProcessObservation::PidReused { .. }
        )),
        "descendant leaked: {:?}",
        observe_process(&child_identity)
    );
    assert!(
        wait_until(Duration::from_secs(3), || {
            let group_alive =
                (unsafe { libc::kill(-(handle.identity.pid as libc::pid_t), 0) }) == 0;
            !group_alive
        }),
        "process group leaked"
    );

    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity],
        &[handle.identity.pid],
    );
}

#[test]
fn kill_sigkill_reaps_and_reap_is_idempotent() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("kill9");
    let ready_file = dir.join("ready");
    let script = dir.write_script("ready.sh", ": > \"$READY_FILE\"\nexec sleep 300");
    let spec = shell_spec(&script).env("READY_FILE", ready_file.as_os_str());
    let mut supervisor = ProcessSupervisor::new();
    let handle = supervisor.spawn(&spec).expect("spawn");
    let probe = ready_file.clone();
    supervisor
        .wait_ready(handle, &ReadyPolicy::new(5_000, "ready"), move || {
            probe.exists()
        })
        .expect("ready");

    let outcome = supervisor.kill(handle, 3_000).expect("kill -9");
    assert!(!outcome.already_exited);
    assert!(!outcome.term_signal_sent);
    assert!(outcome.kill_signal_sent);
    assert!(!outcome.escalated);
    assert_eq!(outcome.exit.signal, Some(libc::SIGKILL));
    assert_eq!(outcome.exit.status_code(), 128 + libc::SIGKILL);
    assert_eq!(supervisor.live_count(), 0);

    let first_reap = supervisor.reap(handle).expect("reap completed");
    assert_eq!(first_reap, Some(outcome.exit));
    let second_reap = supervisor.reap(handle).expect("double reap idempotent");
    assert_eq!(second_reap, Some(outcome.exit));
    assert!(supervisor.reap_exited().expect("pass").is_empty());
    let second_stop = supervisor
        .stop(handle, &StopPolicy::default())
        .expect("stop after exit");
    assert!(second_stop.already_exited);
    assert_eq!(second_stop.exit, outcome.exit);
    let second_kill = supervisor.kill(handle, 100).expect("kill after exit");
    assert!(second_kill.already_exited);
    assert_eq!(second_kill.exit, outcome.exit);

    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity],
        &[handle.identity.pid],
    );
}

#[test]
fn single_reaper_reports_each_exit_once() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("reaper");
    let exit0 = dir.write_script("exit0.sh", "exit 0");
    let exit17 = dir.write_script("exit17.sh", "exit 17");
    let selfkill = dir.write_script("selfkill.sh", "kill -9 $$");
    let mut supervisor = ProcessSupervisor::new();
    let h0 = supervisor.spawn(&shell_spec(&exit0)).expect("spawn exit0");
    let h17 = supervisor
        .spawn(&shell_spec(&exit17))
        .expect("spawn exit17");
    let h9 = supervisor
        .spawn(&shell_spec(&selfkill))
        .expect("spawn selfkill");
    assert_eq!(supervisor.live_count(), 3);

    let mut exits: BTreeMap<u64, ExitInfo> = BTreeMap::new();
    let mut report_count = 0usize;
    let deadline = Instant::now() + Duration::from_secs(5);
    while exits.len() < 3 && Instant::now() < deadline {
        for ProcessExit { handle, exit } in supervisor.reap_exited().expect("single reaper pass") {
            report_count += 1;
            assert!(
                exits.insert(handle.key, exit).is_none(),
                "exit reported twice for key {}",
                handle.key
            );
        }
        if exits.len() < 3 {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(exits.len(), 3, "all children reaped");
    assert_eq!(report_count, 3, "each exit reported exactly once");
    assert_eq!(exits[&h0.key].code, Some(0));
    assert!(exits[&h0.key].success());
    assert_eq!(exits[&h17.key].code, Some(17));
    assert_eq!(exits[&h9.key].signal, Some(libc::SIGKILL));
    assert_eq!(supervisor.live_count(), 0);
    assert!(supervisor.reap_exited().expect("drained").is_empty());
    for handle in [h0, h17, h9] {
        assert_eq!(
            supervisor.reap(handle).expect("idempotent reap"),
            Some(exits[&handle.key])
        );
        assert_eq!(supervisor.exit_status(handle), Some(exits[&handle.key]));
    }

    let identities = [h0.identity, h17.identity, h9.identity];
    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &identities,
        &[h0.identity.pid, h17.identity.pid, h9.identity.pid],
    );
}

#[test]
fn wait_exit_respects_timeout_and_observes_delayed_exit() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("waitex");
    let script = dir.write_script("delayed.sh", "sleep 1\nexit 5");
    let mut supervisor = ProcessSupervisor::new();
    let handle = supervisor.spawn(&shell_spec(&script)).expect("spawn");
    assert_eq!(
        supervisor
            .wait_exit(handle, Duration::from_millis(100))
            .expect("bounded wait"),
        None
    );
    assert_eq!(supervisor.live_count(), 1);
    let exit = supervisor
        .wait_exit(handle, Duration::from_secs(3))
        .expect("wait until exit")
        .expect("child exits");
    assert_eq!(exit.code, Some(5));
    assert_eq!(supervisor.live_count(), 0);
    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity],
        &[handle.identity.pid],
    );
}

#[test]
fn wait_ready_detects_early_exit_and_reaps() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("early");
    let script = dir.write_script("exit23.sh", "exit 23");
    let mut supervisor = ProcessSupervisor::new();
    let handle = supervisor
        .spawn(&shell_spec(&script))
        .expect("spawn early exit");
    let error = supervisor
        .wait_ready(handle, &ReadyPolicy::new(2_000, "ready"), || false)
        .expect_err("early exit is a structured error");
    match error {
        ProcessError::ChildExited { child, status } => {
            assert_eq!(child, handle.identity.pid);
            assert_eq!(status, 23);
        }
        other => panic!("expected ChildExited, got {other:?}"),
    }
    assert_eq!(supervisor.live_count(), 0);
    assert_eq!(
        supervisor.exit_status(handle).map(|exit| exit.code),
        Some(Some(23))
    );
    assert_eq!(
        supervisor.reap(handle).expect("idempotent").map(|e| e.code),
        Some(Some(23))
    );
    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity],
        &[handle.identity.pid],
    );
}

#[test]
fn stdio_file_input_output_append_and_modes() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("stdio");
    let input = dir.join("stdin.txt");
    let stdout_log = dir.join("stdout.log");
    let stderr_log = dir.join("stderr.log");
    write_utf8_file(&input, "hello\n");
    let script = dir.write_script(
        "echo.sh",
        "IFS= read -r line\n\
printf 'out:%s\\n' \"$line\"\n\
printf 'err:%s\\n' \"$line\" >&2\nexit 0",
    );
    let spec = shell_spec(&script)
        .stdin(StdioSpec::File(input.clone()))
        .stdout(StdioSpec::File(stdout_log.clone()))
        .stderr(StdioSpec::Append(stderr_log.clone()));
    let mut supervisor = ProcessSupervisor::new();
    let handle = supervisor.spawn(&spec).expect("spawn echo");
    let exit = supervisor
        .wait_exit(handle, Duration::from_secs(3))
        .expect("wait")
        .expect("exit");
    assert!(exit.success());
    assert_eq!(std::fs::read_to_string(&stdout_log).unwrap(), "out:hello\n");
    assert_eq!(std::fs::read_to_string(&stderr_log).unwrap(), "err:hello\n");
    assert_eq!(
        std::fs::metadata(&stdout_log).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&stderr_log).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity],
        &[handle.identity.pid],
    );
}

#[test]
fn fd_stdio_dup_supports_fifo_serial_control_without_closing_caller_fd() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("fifo");
    let fifo = dir.create_fifo("serial.fifo");
    let ready_file = dir.join("ready");
    let log = dir.join("stdout.log");
    let script = dir.write_script(
        "serial.sh",
        "IFS= read -r line\n\
printf '%s' \"$line\" > \"$READY_FILE\"\n\
exec sleep 300",
    );
    let mut fifo_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fifo)
        .expect("open fifo O_RDWR");
    let spec = shell_spec(&script)
        .env("READY_FILE", ready_file.as_os_str())
        .stdin(StdioSpec::from_file(&fifo_file))
        .stdout(output_spec(&log));
    let mut supervisor = ProcessSupervisor::new();
    let handle = supervisor
        .spawn(&spec)
        .expect("spawn with duplicated fifo stdin");
    fifo_file
        .write_all(b"GO\n")
        .expect("write GO to caller fifo fd");
    fifo_file.flush().expect("flush fifo");
    let ready_probe = ready_file.clone();
    supervisor
        .wait_ready_with(handle, &ReadyPolicy::new(5_000, "serial-go"), move |_| {
            std::fs::read(&ready_probe)
                .map(|bytes| bytes == b"GO")
                .unwrap_or(false)
        })
        .expect("child received GO on duplicated fifo stdin");
    assert_eq!(std::fs::read(&ready_file).unwrap(), b"GO");
    // The caller still owns a usable write side of the FIFO after spawn.
    fifo_file
        .write_all(b"PING\n")
        .expect("caller fifo fd still usable after spawn");
    fifo_file.flush().expect("flush second write");

    let outcome = supervisor
        .stop(
            handle,
            &StopPolicy::default()
                .with_term_grace_ms(1_000)
                .with_kill_grace_ms(2_000),
        )
        .expect("stop fifo child");
    assert!(!outcome.already_exited);
    drop(fifo_file);
    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity],
        &[handle.identity.pid],
    );
}

#[test]
fn many_sandboxes_release_all_pidfds_and_spawn_no_threads() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("pidfds");
    let script = dir.write_script("ready.sh", ": > \"$READY_FILE\"\nexec sleep 300");
    let mut supervisor = ProcessSupervisor::new();
    let mut handles = Vec::new();
    for index in 0..8 {
        let ready_file = dir.join(&format!("ready-{index}"));
        let log_file = dir.join(&format!("log-{index}"));
        let spec = shell_spec(&script)
            .env("READY_FILE", ready_file.as_os_str())
            .stdout(output_spec(&log_file));
        let handle = supervisor.spawn(&spec).expect("spawn sandbox dummy");
        let probe = ready_file.clone();
        supervisor
            .wait_ready(handle, &ReadyPolicy::new(5_000, "ready"), move || {
                probe.exists()
            })
            .expect("ready");
        handles.push(handle);
    }
    let live_snapshot = snapshot_process();
    assert_eq!(
        live_snapshot.pidfds,
        baseline.pidfds + handles.len(),
        "each supervised process holds exactly one pidfd"
    );
    for handle in &handles {
        let outcome = supervisor
            .stop(
                *handle,
                &StopPolicy::default()
                    .with_term_grace_ms(1_000)
                    .with_kill_grace_ms(2_000),
            )
            .expect("stop");
        assert!(!outcome.already_exited);
    }
    let identities: Vec<_> = handles.iter().map(|handle| handle.identity).collect();
    let groups: Vec<_> = handles.iter().map(|handle| handle.identity.pid).collect();
    assert_leak_free(&baseline, test_root().as_path(), &identities, &groups);

    // Prove thread invariance in a filtered child test binary (libtest's
    // own worker-thread churn in this parent process is unrelated to us).
    let exe = std::env::current_exe().expect("current test exe");
    let out = dir.join("thread-helper.out");
    let err = dir.join("thread-helper.err");
    let helper = ProcessSpec::new(exe)
        .args([
            "--exact",
            "thread_invariance_helper",
            "--ignored",
            "--nocapture",
        ])
        .env("AGENTVFS_PROCESS_TEST_ROOT", test_root().as_os_str())
        .stdout(output_spec(&out))
        .stderr(output_spec(&err));
    let helper_handle = supervisor.spawn(&helper).expect("spawn thread helper");
    let helper_exit = supervisor
        .wait_exit(helper_handle, Duration::from_secs(15))
        .expect("wait thread helper")
        .expect("thread helper exits");
    assert!(
        helper_exit.success(),
        "thread helper failed: {helper_exit:?}\nstdout: {}\nstderr: {}",
        std::fs::read_to_string(&out).unwrap_or_default(),
        std::fs::read_to_string(&err).unwrap_or_default()
    );
    let mut all_identities = identities;
    all_identities.push(helper_handle.identity);
    let mut all_groups = groups;
    all_groups.push(helper_handle.identity.pid);
    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &all_identities,
        &all_groups,
    );
}

#[test]
fn supervisor_drop_kills_and_reaps_leftover_children() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("drop");
    let script = dir.write_script("ready.sh", ": > \"$READY_FILE\"\nexec sleep 300");
    let mut identities = Vec::new();
    {
        let mut supervisor = ProcessSupervisor::new();
        for index in 0..2 {
            let ready_file = dir.join(&format!("ready-{index}"));
            let spec = shell_spec(&script).env("READY_FILE", ready_file.as_os_str());
            let handle = supervisor.spawn(&spec).expect("spawn");
            let probe = ready_file.clone();
            supervisor
                .wait_ready(handle, &ReadyPolicy::new(5_000, "ready"), move || {
                    probe.exists()
                })
                .expect("ready");
            identities.push(handle.identity);
        }
        assert_eq!(supervisor.live_count(), 2);
    }
    let groups: Vec<_> = identities.iter().map(|identity| identity.pid).collect();
    assert_leak_free(&baseline, test_root().as_path(), &identities, &groups);
}

#[test]
fn zombie_observation_distinguishes_unreaped_exit() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("zombie");
    let script = dir.write_script("exit0.sh", "exit 0");
    let mut supervisor = ProcessSupervisor::new();
    let handle = supervisor.spawn(&shell_spec(&script)).expect("spawn");
    assert!(wait_until(Duration::from_secs(3), || {
        proc_state_char(handle.identity.pid) == Some('Z')
    }));
    match observe_process(&handle.identity).expect("observe zombie") {
        ProcessObservation::Zombie { identity } => assert_eq!(identity, handle.identity),
        other => panic!("expected Zombie, got {other:?}"),
    }
    let exits = supervisor.reap_exited().expect("reap zombie");
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0].exit.code, Some(0));
    assert_eq!(supervisor.live_count(), 0);
    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity],
        &[handle.identity.pid],
    );
}

fn wait_identity_gone(identity: &FcProcessIdentity) {
    assert!(
        wait_until(Duration::from_secs(3), || {
            matches!(
                observe_process(identity).expect("observe identity"),
                ProcessObservation::Gone | ProcessObservation::PidReused { .. }
            )
        }),
        "process leaked: pid {} start {} observed {:?}",
        identity.pid,
        identity.start_time_ticks,
        observe_process(identity)
    );
}

fn assert_process_group_esrch(pgid: u32) {
    assert!(
        !process_group_alive(pgid),
        "process group {pgid} must be ESRCH"
    );
}

fn wait_exited_leader_with_child(
    supervisor: &mut ProcessSupervisor,
    dir: &TestDir,
    tag: &str,
    ignore_term_child: bool,
) -> (
    agentvfs::sandbox_runtime_process::ProcessHandle,
    FcProcessIdentity,
) {
    let ready_file = dir.join(&format!("{tag}.ready"));
    let child_file = dir.join(&format!("{tag}.child"));
    let script_body = if ignore_term_child {
        "sh -c 'trap \"\" TERM; echo $$ > \"$CHILD_FILE\"; exec sleep 300' &\n\
: > \"$READY_FILE\"\nexit 0"
    } else {
        "sh -c 'echo $$ > \"$CHILD_FILE\"; exec sleep 300' &\n\
: > \"$READY_FILE\"\nexit 0"
    };
    let script = dir.write_script(&format!("{tag}.sh"), script_body);
    let spec = shell_spec(&script)
        .env("READY_FILE", ready_file.as_os_str())
        .env("CHILD_FILE", child_file.as_os_str());
    let handle = supervisor.spawn(&spec).expect("spawn exited-leader tree");
    assert!(
        wait_until(Duration::from_secs(5), || {
            ready_file.exists()
                && proc_state_char(handle.identity.pid) == Some('Z')
                && child_file.metadata().map(|m| m.len() > 0).unwrap_or(false)
        }),
        "leader did not become a zombie with a live child"
    );
    let child_pid: u32 = std::fs::read_to_string(&child_file)
        .expect("read child pid")
        .trim()
        .parse()
        .expect("parse child pid");
    assert_ne!(child_pid, handle.identity.pid);
    let child_identity = process_identity(child_pid).expect("child identity");
    assert!(matches!(
        observe_process(&child_identity).expect("observe child"),
        ProcessObservation::Running { .. } | ProcessObservation::Zombie { .. }
    ));
    assert!(
        process_group_alive(handle.identity.pid),
        "exited leader's process group should still contain the descendant"
    );
    (handle, child_identity)
}

#[test]
fn stop_escalates_for_term_ignoring_descendant_after_leader_exits() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("grpstop");
    let ready_file = dir.join("ready");
    let child_file = dir.join("child");
    let script = dir.write_script(
        "stop-tree.sh",
        "sh -c 'trap \"\" TERM; echo $$ > \"$CHILD_FILE\"; : > \"$READY_FILE\"; while :; do sleep 1; done' &\nwait",
    );
    let spec = shell_spec(&script)
        .env("READY_FILE", ready_file.as_os_str())
        .env("CHILD_FILE", child_file.as_os_str());
    let mut supervisor = ProcessSupervisor::new();
    let handle = supervisor.spawn(&spec).expect("spawn stop-tree");
    let probe = ready_file.clone();
    supervisor
        .wait_ready(handle, &ReadyPolicy::new(5_000, "stop-repro"), move || {
            probe.exists()
        })
        .expect("ready");
    let child_pid: u32 = std::fs::read_to_string(&child_file)
        .expect("read descendant pid")
        .trim()
        .parse()
        .expect("parse descendant pid");
    let child_identity = process_identity(child_pid).expect("descendant identity");

    let outcome = supervisor
        .stop(
            handle,
            &StopPolicy::default()
                .with_term_grace_ms(300)
                .with_kill_grace_ms(3_000),
        )
        .expect("stop cleans term-ignoring descendant");
    assert!(!outcome.already_exited);
    assert!(outcome.term_signal_sent);
    assert!(
        outcome.kill_signal_sent,
        "descendant ignoring TERM requires SIGKILL escalation"
    );
    assert!(outcome.escalated);
    assert_eq!(outcome.exit.signal, Some(libc::SIGTERM));
    assert_process_group_esrch(handle.identity.pid);
    assert_eq!(supervisor.live_count(), 0);
    wait_identity_gone(&handle.identity);
    wait_identity_gone(&child_identity);

    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity, child_identity],
        &[handle.identity.pid],
    );
}

#[test]
fn stop_cleans_exited_leader_with_term_ignoring_descendant() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("grpzstop");
    let mut supervisor = ProcessSupervisor::new();
    let (handle, child_identity) =
        wait_exited_leader_with_child(&mut supervisor, &dir, "zstop", true);

    let outcome = supervisor
        .stop(
            handle,
            &StopPolicy::default()
                .with_term_grace_ms(200)
                .with_kill_grace_ms(3_000),
        )
        .expect("stop after exited leader cleans descendant");
    assert!(!outcome.already_exited);
    assert!(outcome.term_signal_sent);
    assert!(outcome.kill_signal_sent);
    assert!(outcome.escalated);
    assert_eq!(outcome.exit.code, Some(0));
    assert_process_group_esrch(handle.identity.pid);
    assert_eq!(supervisor.live_count(), 0);
    wait_identity_gone(&handle.identity);
    wait_identity_gone(&child_identity);

    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity, child_identity],
        &[handle.identity.pid],
    );
}

#[test]
fn kill_cleans_exited_leader_with_live_descendant() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("grpzkill");
    let mut supervisor = ProcessSupervisor::new();
    let (handle, child_identity) =
        wait_exited_leader_with_child(&mut supervisor, &dir, "zkill", false);

    let outcome = supervisor
        .kill(handle, 3_000)
        .expect("kill after exited leader cleans descendant");
    assert!(!outcome.already_exited);
    assert!(!outcome.term_signal_sent);
    assert!(outcome.kill_signal_sent);
    assert!(!outcome.escalated);
    assert_eq!(outcome.exit.code, Some(0));
    assert_process_group_esrch(handle.identity.pid);
    assert_eq!(supervisor.live_count(), 0);
    wait_identity_gone(&handle.identity);
    wait_identity_gone(&child_identity);

    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity, child_identity],
        &[handle.identity.pid],
    );
}

#[test]
fn drop_cleans_exited_leader_group_and_descendant() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("grpzdrop");
    let mut supervisor = ProcessSupervisor::new();
    let (handle, child_identity) =
        wait_exited_leader_with_child(&mut supervisor, &dir, "zdrop", false);
    let pgid = handle.identity.pid;
    drop(supervisor);
    assert_process_group_esrch(pgid);
    wait_identity_gone(&handle.identity);
    wait_identity_gone(&child_identity);
    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity, child_identity],
        &[pgid],
    );
}

#[test]
fn drop_kills_live_leader_and_its_descendants() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("grpdrop2");
    let ready_file = dir.join("ready");
    let child_file = dir.join("child");
    let script = dir.write_script(
        "live-tree.sh",
        "sh -c 'echo $$ > \"$CHILD_FILE\"; exec sleep 300' &\n\
while [ ! -s \"$CHILD_FILE\" ]; do sleep 0.01; done\n\
: > \"$READY_FILE\"\nwait",
    );
    let spec = shell_spec(&script)
        .env("READY_FILE", ready_file.as_os_str())
        .env("CHILD_FILE", child_file.as_os_str());
    let mut supervisor = ProcessSupervisor::new();
    let handle = supervisor.spawn(&spec).expect("spawn live tree");
    let probe = ready_file.clone();
    supervisor
        .wait_ready(handle, &ReadyPolicy::new(5_000, "ready"), move || {
            probe.exists()
        })
        .expect("ready");
    let child_pid: u32 = std::fs::read_to_string(&child_file)
        .expect("read child pid")
        .trim()
        .parse()
        .expect("parse child pid");
    let child_identity = process_identity(child_pid).expect("child identity");
    let pgid = handle.identity.pid;
    drop(supervisor);
    assert_process_group_esrch(pgid);
    wait_identity_gone(&handle.identity);
    wait_identity_gone(&child_identity);
    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[handle.identity, child_identity],
        &[pgid],
    );
}

#[test]
fn reaper_and_wait_exit_clean_group_before_releasing_exit() {
    let _guard = serial_guard();
    let baseline = snapshot_process();
    let dir = TestDir::new("grpreap");
    let mut supervisor = ProcessSupervisor::new();

    // Non-blocking single reaper: exit is only reported after the owned
    // group descendants are gone and the group is ESRCH.
    let (first, first_child) = wait_exited_leader_with_child(&mut supervisor, &dir, "reap1", false);
    let first_exit = {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let exits = supervisor.reap_exited().expect("reap pass");
            if let Some(event) = exits.into_iter().find(|event| event.handle == first) {
                break event;
            }
            assert!(Instant::now() < deadline, "reaper did not release exit");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    assert_eq!(first_exit.exit.code, Some(0));
    assert_process_group_esrch(first.identity.pid);
    assert_eq!(supervisor.live_count(), 0);
    wait_identity_gone(&first.identity);
    wait_identity_gone(&first_child);
    assert!(supervisor.reap_exited().expect("drained").is_empty());

    // wait_exit likewise waits for owned group cleanup before returning.
    let (second, second_child) =
        wait_exited_leader_with_child(&mut supervisor, &dir, "reap2", false);
    let exit = supervisor
        .wait_exit(second, Duration::from_secs(3))
        .expect("wait_exit")
        .expect("leader exits");
    assert_eq!(exit.code, Some(0));
    assert_process_group_esrch(second.identity.pid);
    assert_eq!(supervisor.live_count(), 0);
    wait_identity_gone(&second.identity);
    wait_identity_gone(&second_child);

    assert_leak_free(
        &baseline,
        test_root().as_path(),
        &[first.identity, first_child, second.identity, second_child],
        &[first.identity.pid, second.identity.pid],
    );
}
