use rusqlite::params;
use serde_json::json;

use super::Scope;
use crate::testutil::{demo, temp_root};
use crate::{Studio, db};

fn insert_run(s: &Studio, project_id: i64, budget: Option<f64>) -> i64 {
    let conn = s.conn();
    conn.execute(
        "INSERT INTO runs (project_id, origin, budget, status, created_at) VALUES (?1, 'gui', ?2, 'running', ?3)",
        params![project_id, budget, db::now()],
    )
    .unwrap();
    conn.last_insert_rowid()
}

/// A queued job; `minutes_ago` back-dates `queued_at` to test aging.
#[allow(clippy::too_many_arguments)]
fn insert_job(
    s: &Studio,
    run: i64,
    project_id: i64,
    kind: &str,
    lane: &str,
    priority: i64,
    deps: &[i64],
    payload: serde_json::Value,
    minutes_ago: i64,
) -> i64 {
    let queued = (chrono::Utc::now() - chrono::Duration::minutes(minutes_ago))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let conn = s.conn();
    conn.execute(
        "INSERT INTO jobs (run_id, project_id, kind, lane, target_kind, target_id, priority, depends_on_json,
           idempotency_key, input_hash, payload_json, status, queued_at)
         VALUES (?1, ?2, ?3, ?4, 'project', ?2, ?5, ?6, ?7, 'h', ?8, 'queued', ?9)",
        params![run, project_id, kind, lane, priority, json!(deps).to_string(),
            format!("key-{}", payload), payload.to_string(), queued],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn status(s: &Studio, table: &str, id: i64) -> String {
    s.conn()
        .query_row(
            &format!("SELECT status FROM {table} WHERE id = ?1"),
            [id],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn same_input_runs_once() {
    let s = Studio::open_ephemeral(&temp_root("idem")).unwrap();
    let p = demo(&s, "mock-text");
    let a = s.plan(p.id, Scope::default(), "gui").unwrap();
    let b = s.plan(p.id, Scope::default(), "gui").unwrap();
    assert_eq!(a.label, "Generate Concept");
    s.commit_plan(a.id, "gui").unwrap();
    assert!(
        s.commit_plan(a.id, "gui")
            .unwrap_err()
            .to_string()
            .contains("already run")
    );
    // A second plan for the same work is outdated once the first is queued.
    assert!(
        s.commit_plan(b.id, "gui")
            .unwrap_err()
            .to_string()
            .contains("estimate again")
    );
    assert_eq!(s.run_until_idle().unwrap(), 1);
    let versions: i64 = s
        .conn()
        .query_row("SELECT count(*) FROM story_steps", [], |r| r.get(0))
        .unwrap();
    assert_eq!(versions, 1);
    // Nothing is stale now, so there is nothing to run.
    let again = s.plan(p.id, Scope::default(), "gui").unwrap();
    assert!(again.items.is_empty());
    assert_eq!(again.label, "Waiting to confirm Concept");
}

#[test]
fn restart_resumes_after_kill() {
    let root = temp_root("restart");
    let project_id = {
        let s = Studio::open_test_file(&root).unwrap();
        let p = demo(&s, "mock-text");
        let plan = s.plan(p.id, Scope::default(), "gui").unwrap();
        let run = s.commit_plan(plan.id, "gui").unwrap();
        // A paid media job mid-flight with no vendor task id yet.
        let video = insert_job(&s, run, p.id, "video.shot", "video", 50, &[], json!({}), 0);
        s.conn()
            .execute("UPDATE jobs SET status = 'running' WHERE id = ?1", [video])
            .unwrap();
        // A paid job already submitted to the vendor.
        let waiting = insert_job(
            &s,
            run,
            p.id,
            "video.shot",
            "video",
            50,
            &[],
            json!({"n": 2}),
            0,
        );
        s.conn()
            .execute(
                "UPDATE jobs SET status = 'waiting_external', external_task_id = 'mock:5:16:16' WHERE id = ?1",
                [waiting],
            )
            .unwrap();
        // Claimed, then the process dies before finishing.
        assert!(s.claim_next().unwrap().is_some());
        p.id
    };
    let s = Studio::open_test_file(&root).unwrap();
    assert_eq!(s.recover().unwrap(), (2, 1));
    let resumed: (String, String) = s
        .conn()
        .query_row(
            "SELECT status, external_task_id FROM jobs WHERE external_task_id IS NOT NULL",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        resumed,
        ("queued".into(), "mock:5:16:16".into()),
        "polls again, never resubmits"
    );
    assert_eq!(s.run_until_idle().unwrap(), 2);
    assert!(s.latest_step(project_id, "creative").unwrap().is_some());
    let interrupted: String = s
        .conn()
        .query_row(
            "SELECT error_kind FROM jobs WHERE kind = 'video.shot'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(interrupted, "interrupted");
    std::fs::remove_dir_all(root).ok();
}

#[test]
fn failure_blocks_downstream_until_retry_succeeds() {
    let s = Studio::open_ephemeral(&temp_root("block")).unwrap();
    let p = demo(&s, "mock-fail");
    let run = insert_run(&s, p.id, None);
    let a = insert_job(
        &s,
        run,
        p.id,
        "writer.creative",
        "text",
        50,
        &[],
        json!({"n": 1}),
        0,
    );
    let b = insert_job(
        &s,
        run,
        p.id,
        "writer.creative",
        "text",
        50,
        &[a],
        json!({"n": 2}),
        0,
    );
    s.run_until_idle().unwrap();
    assert_eq!(status(&s, "jobs", a), "failed");
    assert_eq!(status(&s, "jobs", b), "blocked");
    assert_eq!(status(&s, "runs", run), "failed");
    let kind: String = s
        .conn()
        .query_row("SELECT error_kind FROM jobs WHERE id = ?1", [a], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(kind, "unavailable");

    s.conn()
        .execute("UPDATE accounts SET models_json = '[\"mock-text\"]'", [])
        .unwrap();
    s.retry_job(a).unwrap();
    assert_eq!(status(&s, "jobs", b), "queued");
    assert_eq!(s.run_until_idle().unwrap(), 2);
    assert_eq!(status(&s, "jobs", b), "succeeded");
    assert_eq!(status(&s, "runs", run), "succeeded");
}

#[test]
fn dismiss_drops_failed_job_and_its_blocked_chain() {
    let s = Studio::open_ephemeral(&temp_root("dismiss")).unwrap();
    let p = demo(&s, "mock-fail");
    let run = insert_run(&s, p.id, None);
    let job = |n: i64, deps: &[i64]| {
        insert_job(
            &s,
            run,
            p.id,
            "writer.creative",
            "text",
            50,
            deps,
            json!({"n": n}),
            0,
        )
    };
    let a = job(1, &[]);
    let b = job(2, &[a]);
    let c = job(3, &[b]);
    s.run_until_idle().unwrap();
    assert_eq!(status(&s, "jobs", c), "blocked");
    assert_eq!(s.queue(p.id).unwrap().pending.len(), 1);

    s.dismiss_job(a).unwrap();
    for id in [a, b, c] {
        assert_eq!(status(&s, "jobs", id), "cancelled");
    }
    assert_ne!(status(&s, "runs", run), "failed");
    assert!(s.queue(p.id).unwrap().pending.is_empty());
    assert!(s.dismiss_job(a).is_err());
}

#[test]
fn priority_with_aging() {
    let s = Studio::open_ephemeral(&temp_root("aging")).unwrap();
    let p = demo(&s, "mock-text");
    let run = insert_run(&s, p.id, None);
    let fresh_low = insert_job(&s, run, p.id, "x", "text", 10, &[], json!({"n": 1}), 0);
    let high = insert_job(&s, run, p.id, "x", "text", 50, &[], json!({"n": 2}), 0);
    let old_low = insert_job(&s, run, p.id, "x", "text", 10, &[], json!({"n": 3}), 60);
    let order: Vec<i64> = std::iter::from_fn(|| s.claim_next().unwrap().map(|j| j.id)).collect();
    // 10 + 60 minutes waiting outranks 50.
    assert_eq!(order, vec![old_low, high, fresh_low]);
}

#[test]
fn budget_pauses_run() {
    let s = Studio::open_ephemeral(&temp_root("budget")).unwrap();
    let p = demo(&s, "mock-text");
    let run = insert_run(&s, p.id, Some(1.0));
    insert_job(
        &s,
        run,
        p.id,
        "x",
        "text",
        50,
        &[],
        json!({"estimate": 2.0}),
        0,
    );
    assert!(s.claim_next().unwrap().is_none());
    assert_eq!(status(&s, "runs", run), "paused");
    let q = s.queue(p.id).unwrap();
    assert!(q.paused_runs[0].1.contains("Over budget"));
}

#[test]
fn lane_limit_holds() {
    let s = Studio::open_ephemeral(&temp_root("lane")).unwrap();
    let p = demo(&s, "mock-text");
    let run = insert_run(&s, p.id, None);
    for n in 0..3 {
        insert_job(&s, run, p.id, "x", "local", 50, &[], json!({ "n": n }), 0);
    }
    assert!(s.claim_next().unwrap().is_some());
    assert!(s.claim_next().unwrap().is_some());
    assert!(s.claim_next().unwrap().is_none(), "local lane allows 2");
}

#[test]
fn cancel_discards_running_result() {
    let s = Studio::open_ephemeral(&temp_root("cancel")).unwrap();
    let p = demo(&s, "mock-text");
    let plan = s.plan(p.id, Scope::default(), "gui").unwrap();
    let run = s.commit_plan(plan.id, "gui").unwrap();
    let job = s.claim_next().unwrap().unwrap();
    s.cancel_run(run).unwrap();
    s.execute(&job);
    assert_eq!(status(&s, "jobs", job.id), "cancelled");
    assert!(s.latest_step(p.id, "creative").unwrap().is_none());
}

#[test]
fn lease_is_exclusive_until_stale() {
    let s = Studio::open_ephemeral(&temp_root("lease")).unwrap();
    assert!(s.acquire_lease("a").unwrap());
    assert!(!s.acquire_lease("b").unwrap());
    assert!(s.acquire_lease("a").unwrap());
    s.conn()
        .execute(
            "UPDATE runner_lease SET heartbeat_at = '2000-01-01T00:00:00Z'",
            [],
        )
        .unwrap();
    assert!(s.acquire_lease("b").unwrap());
    assert!(!s.acquire_lease("a").unwrap());
}

#[test]
fn reworks_past_their_share_of_the_budget_go_to_a_person() {
    let s = Studio::open_ephemeral(&temp_root("rework-budget")).unwrap();
    let p = demo(&s, "mock-text");
    let gen_id = {
        let conn = s.conn();
        conn.execute(
            "INSERT INTO generations (project_id, owner_kind, owner_id, media, slot, input_hash, reason, status, created_at)
             VALUES (?1, 'node', 1, 'image', 'out', 'h', 'initial', 'succeeded', ?2)",
            params![p.id, db::now()],
        )
        .unwrap();
        conn.last_insert_rowid()
    };
    // Budget ¥10 → ¥3 for reworks; ¥2 already spent on one.
    let run = insert_run(&s, p.id, Some(10.0));
    let done = insert_job(
        &s,
        run,
        p.id,
        "x",
        "image",
        50,
        &[],
        json!({"rework_of": gen_id, "attempt": 1}),
        0,
    );
    s.conn()
        .execute(
            "UPDATE jobs SET status = 'succeeded' WHERE id = ?1;",
            [done],
        )
        .unwrap();
    s.conn()
        .execute(
            "INSERT INTO costs (job_id, run_id, project_id, amount, estimated, created_at) VALUES (?1, ?2, ?3, 2.0, 0, ?4)",
            params![done, run, p.id, db::now()],
        )
        .unwrap();
    // A person's own redo is not counted against it; the next automatic one (¥2) is.
    let manual = insert_job(
        &s,
        run,
        p.id,
        "x",
        "image",
        50,
        &[],
        json!({"rework_of": gen_id, "manual": true, "estimate": 2.0}),
        0,
    );
    let auto = insert_job(
        &s,
        run,
        p.id,
        "x",
        "image",
        50,
        &[],
        json!({"rework_of": gen_id, "attempt": 2, "estimate": 2.0}),
        0,
    );
    assert_eq!(s.claim_next().unwrap().map(|j| j.id), Some(manual));
    assert!(s.claim_next().unwrap().is_none());
    assert_eq!(status(&s, "jobs", auto), "skipped");
    let reviews = s.list_reviews(p.id).unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].generation_id, gen_id);
}
