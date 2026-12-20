use super::{
    initialize_scheduler_schema, load_jobs, recover_interrupted_jobs, run_job, run_job_by_id,
    scheduler_tick, upsert_job, CronField, CronSchedule, SchedulerPaths,
};
use common::config::JobDefinition;
use rusqlite::Connection;

#[test]
fn empty_jobs_file_is_a_valid_empty_schedule() {
    let path = std::env::temp_dir().join(format!(
        "irowclaw-empty-jobs-test-{}.toml",
        std::process::id()
    ));
    std::fs::write(&path, "").expect("write empty jobs file");
    let jobs = load_jobs(&path).expect("load empty jobs");
    assert!(jobs.jobs.is_empty());
    let _ = std::fs::remove_file(path);
}

#[test]
fn jobs_can_be_created_and_replaced_through_the_scheduler_api() {
    let path = std::env::temp_dir().join(format!(
        "irowclaw-upsert-jobs-test-{}.toml",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let job = JobDefinition {
        id: "cron-e2e".to_string(),
        schedule: "* * * * *".to_string(),
        description: Some("initial".to_string()),
        task: "echo first".to_string(),
    };
    upsert_job(&path, job).expect("create scheduled job");

    let replacement = JobDefinition {
        id: "cron-e2e".to_string(),
        schedule: "0 * * * *".to_string(),
        description: Some("replacement".to_string()),
        task: "echo second".to_string(),
    };
    upsert_job(&path, replacement).expect("replace scheduled job");

    let jobs = load_jobs(&path).expect("load scheduled jobs");
    assert_eq!(jobs.jobs.len(), 1);
    assert_eq!(jobs.jobs[0].schedule, "0 * * * *");
    assert_eq!(jobs.jobs[0].task, "echo second");

    let invalid = JobDefinition {
        id: "../escape".to_string(),
        schedule: "* * * * *".to_string(),
        description: None,
        task: "echo invalid".to_string(),
    };
    assert!(upsert_job(&path, invalid).is_err());
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn scheduler_marks_due_job_triggered() {
    let root = std::env::temp_dir().join(format!("irowclaw-scheduler-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create test root");

    let cron_dir = root.join("cron");
    let logs_dir = root.join("logs");
    let db_path = root.join("db").join("ironclaw.db");
    std::fs::create_dir_all(&cron_dir).expect("create cron dir");
    std::fs::create_dir_all(root.join("db")).expect("create db dir");

    let jobs_path = cron_dir.join("jobs.toml");
    let jobs = "jobs = [{ id = 'job1', schedule = '* * * * *', task = 'echo hi' }]\n".to_string();
    std::fs::write(&jobs_path, jobs).expect("write jobs");

    let conn = Connection::open(&db_path).expect("open db");
    initialize_scheduler_schema(&conn).expect("init scheduler schema");
    drop(conn);

    let paths = SchedulerPaths {
        jobs_path,
        logs_dir: logs_dir.clone(),
        db_path: db_path.clone(),
    };
    let triggered = scheduler_tick(&paths).await.expect("tick");
    assert_eq!(triggered, vec!["job1".to_string()]);

    let conn = Connection::open(&db_path).expect("open db for verify");
    let status: String = conn
        .query_row(
            "select status from scheduler_state where job_id = 'job1'",
            [],
            |row| row.get(0),
        )
        .expect("state row");
    assert_eq!(status, "triggered");

    let has_logs = std::fs::read_dir(&logs_dir)
        .ok()
        .and_then(|mut iter| iter.next())
        .is_some();
    assert!(!has_logs);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn scheduled_job_runs_only_after_host_request() {
    let root = std::env::temp_dir().join(format!(
        "irowclaw-scheduler-run-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create test root");

    let cron_dir = root.join("cron");
    let logs_dir = root.join("logs");
    let db_path = root.join("db").join("ironclaw.db");
    std::fs::create_dir_all(&cron_dir).expect("create cron dir");
    std::fs::create_dir_all(root.join("db")).expect("create db dir");

    let jobs_path = cron_dir.join("jobs.toml");
    let jobs =
        "jobs = [{ id = 'job2', schedule = '* * * * *', task = 'echo host-run' }]\n".to_string();
    std::fs::write(&jobs_path, jobs).expect("write jobs");

    let paths = SchedulerPaths {
        jobs_path,
        logs_dir: logs_dir.clone(),
        db_path: db_path.clone(),
    };
    let triggered = scheduler_tick(&paths).await.expect("tick");
    assert_eq!(triggered, vec!["job2".to_string()]);

    let outcome = run_job_by_id(&paths, "job2")
        .await
        .expect("run scheduled job");
    assert!(outcome.ok);
    assert!(!outcome.log_ref.is_empty());

    let conn = Connection::open(&db_path).expect("open db for verify");
    let status: String = conn
        .query_row(
            "select status from scheduler_state where job_id = 'job2'",
            [],
            |row| row.get(0),
        )
        .expect("state row");
    assert_eq!(status, "success");

    let files = std::fs::read_dir(&logs_dir).expect("list logs");
    let mut count = 0usize;
    for file in files {
        if file.is_ok() {
            count = count.saturating_add(1);
        }
    }
    assert_eq!(count, 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn running_job_is_not_retriggered_by_scheduler_ticks() {
    let root = std::env::temp_dir().join(format!(
        "irowclaw-scheduler-running-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("cron")).expect("create cron dir");
    std::fs::create_dir_all(root.join("db")).expect("create db dir");
    std::fs::create_dir_all(root.join("logs")).expect("create logs dir");

    let jobs_path = root.join("cron").join("jobs.toml");
    std::fs::write(
        &jobs_path,
        "jobs = [{ id = 'long-running', schedule = '* * * * *', task = 'sleep 1; echo done' }]\n",
    )
    .expect("write jobs");
    let paths = SchedulerPaths {
        jobs_path,
        logs_dir: root.join("logs"),
        db_path: root.join("db").join("ironclaw.db"),
    };
    let job = JobDefinition {
        id: "long-running".to_string(),
        schedule: "* * * * *".to_string(),
        description: None,
        task: "sleep 1; echo done".to_string(),
    };
    let initial = scheduler_tick(&paths).await.expect("initial tick");
    assert_eq!(initial, vec!["long-running".to_string()]);

    let running_paths = paths.clone();
    let running_job = job.clone();
    let running = tokio::spawn(async move { run_job(&running_paths, &running_job).await });
    let mut running_state = false;
    for _ in 0..50 {
        let conn = Connection::open(&paths.db_path).expect("open state db");
        let status: String = conn
            .query_row(
                "select status from scheduler_state where job_id = 'long-running'",
                [],
                |row| row.get(0),
            )
            .expect("state row");
        if status == "running" {
            running_state = true;
            break;
        }
        drop(conn);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(running_state, "job did not enter running state");

    let duplicate = scheduler_tick(&paths).await.expect("duplicate tick");
    assert!(
        duplicate.is_empty(),
        "running job was retriggered: {duplicate:?}"
    );
    let outcome = running
        .await
        .expect("join running job")
        .expect("run long job");
    assert!(outcome.ok);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn interrupted_trigger_is_requeued_on_runtime_start() {
    let root = std::env::temp_dir().join(format!(
        "irowclaw-scheduler-recovery-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("cron")).expect("create cron dir");
    std::fs::create_dir_all(root.join("db")).expect("create db dir");
    std::fs::create_dir_all(root.join("logs")).expect("create logs dir");

    let jobs_path = root.join("cron").join("jobs.toml");
    std::fs::write(
        &jobs_path,
        "jobs = [{ id = 'recover-me', schedule = '* * * * *', task = 'echo recovered' }]
",
    )
    .expect("write jobs");
    let paths = SchedulerPaths {
        jobs_path,
        logs_dir: root.join("logs"),
        db_path: root.join("db").join("ironclaw.db"),
    };
    let initial = scheduler_tick(&paths).await.expect("initial tick");
    assert_eq!(initial, vec!["recover-me".to_string()]);

    let stale_due_ms = chrono::Utc::now().timestamp_millis() - 120_000;
    let conn = Connection::open(&paths.db_path).expect("open state db");
    conn.execute(
        "update scheduler_state set next_run_ms = ?1 where job_id = 'recover-me'",
        [stale_due_ms],
    )
    .expect("make recovered occurrence stale");
    drop(conn);

    let recovered = recover_interrupted_jobs(&paths.db_path).expect("recover interrupted jobs");
    assert_eq!(recovered, 1);
    let retriggered = scheduler_tick(&paths).await.expect("recovery tick");
    assert_eq!(retriggered, vec!["recover-me".to_string()]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cron_parser_rejects_invalid_field_count() {
    let parsed = CronSchedule::parse("* * * *");
    assert!(parsed.is_err());
}

#[test]
fn cron_parser_rejects_out_of_range_values() {
    let parsed = CronSchedule::parse("70 * * * *");
    assert!(parsed.is_err());
}

#[test]
fn cron_parser_supports_standard_wildcard_steps() {
    let field = CronField::parse("*/10", 0, 59).expect("parse ten-minute step");
    assert!(field.matches(0));
    assert!(field.matches(10));
    assert!(field.matches(50));
    assert!(!field.matches(9));
    assert!(!field.matches(11));
    assert!(CronSchedule::parse("*/10 * * * *").is_ok());
}

#[test]
fn cron_parser_rejects_invalid_wildcard_steps() {
    assert!(CronSchedule::parse("*/0 * * * *").is_err());
    assert!(CronSchedule::parse("*/61 * * * *").is_err());
    assert!(CronSchedule::parse("*/ten * * * *").is_err());
}

#[tokio::test]
async fn run_job_records_failed_status_when_command_fails() {
    let root = std::env::temp_dir().join(format!(
        "irowclaw-scheduler-fail-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    if let Err(err) = std::fs::create_dir_all(&root) {
        panic!("create test root failed: {err}");
    }

    let cron_dir = root.join("cron");
    let logs_dir = root.join("logs");
    let db_path = root.join("db").join("ironclaw.db");
    if let Err(err) = std::fs::create_dir_all(&cron_dir) {
        panic!("create cron dir failed: {err}");
    }
    if let Err(err) = std::fs::create_dir_all(root.join("db")) {
        panic!("create db dir failed: {err}");
    }
    let jobs_path = cron_dir.join("jobs.toml");
    if let Err(err) = std::fs::write(&jobs_path, "jobs = []\n") {
        panic!("write jobs file failed: {err}");
    }

    let paths = SchedulerPaths {
        jobs_path,
        logs_dir: logs_dir.clone(),
        db_path: db_path.clone(),
    };
    let job = JobDefinition {
        id: "job-fail".to_string(),
        schedule: "* * * * *".to_string(),
        description: None,
        task: "echo problem-detail >&2; exit 2".to_string(),
    };
    let outcome = match run_job(&paths, &job).await {
        Ok(value) => value,
        Err(err) => panic!("run job failed: {err}"),
    };
    assert!(!outcome.ok);
    assert!(!outcome.log_ref.is_empty());
    assert!(outcome.stderr.contains("problem-detail"));

    let conn = match Connection::open(&db_path) {
        Ok(value) => value,
        Err(err) => panic!("open db for verify failed: {err}"),
    };
    let status: String = match conn.query_row(
        "select status from scheduler_state where job_id = 'job-fail'",
        [],
        |row| row.get(0),
    ) {
        Ok(value) => value,
        Err(err) => panic!("state row query failed: {err}"),
    };
    assert_eq!(status, "failed");
    let _ = std::fs::remove_dir_all(&root);
}
