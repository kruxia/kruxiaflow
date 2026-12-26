//! The scheduler works out again, when it starts, when each cron schedule
//! next runs (#86).
//!
//! A stored `next_run_at` was computed by the version that stored it. The
//! rows here are written as an earlier version would have left them, with a
//! `next_run_at` the expression does not give, past what
//! `ScheduleService::create` would store.

use chrono::{DateTime, Datelike, Duration, Timelike, Utc, Weekday};
use kruxiaflow_core::events::Announcer;
use kruxiaflow_core::scheduler::{SchedulerConfig, realign_cron_schedules, run_scheduler};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

/// A time no weekly expression gives next
fn far_off() -> DateTime<Utc> {
    Utc::now() + Duration::days(400)
}

struct Stored<'a> {
    name: &'a str,
    cron: Option<&'a str>,
    timezone: Option<&'a str>,
    interval_seconds: Option<i64>,
    enabled: bool,
    next_run_at: DateTime<Utc>,
}

impl<'a> Stored<'a> {
    /// An enabled cron schedule in UTC whose next run is `far_off`
    fn cron(name: &'a str, cron: &'a str) -> Self {
        Stored {
            name,
            cron: Some(cron),
            timezone: None,
            interval_seconds: None,
            enabled: true,
            next_run_at: far_off(),
        }
    }

    async fn insert(self, pool: &PgPool) -> DateTime<Utc> {
        sqlx::query_scalar(
            "INSERT INTO workflow_schedules \
                 (name, definition_name, cron, timezone, interval_seconds, enabled, next_run_at) \
             VALUES ($1, 'any_definition', $2, $3, $4, $5, $6) \
             RETURNING next_run_at",
        )
        .bind(self.name)
        .bind(self.cron)
        .bind(self.timezone)
        .bind(self.interval_seconds)
        .bind(self.enabled)
        .bind(self.next_run_at)
        .fetch_one(pool)
        .await
        .expect("insert schedule")
    }
}

async fn next_run_at(pool: &PgPool, name: &str) -> DateTime<Utc> {
    sqlx::query_scalar("SELECT next_run_at FROM workflow_schedules WHERE name = $1")
        .bind(name)
        .fetch_one(pool)
        .await
        .expect("stored schedule")
}

#[sqlx::test(migrations = "../migrations")]
async fn test_stale_next_run_is_moved_to_what_the_expression_gives(pool: PgPool) {
    Stored::cron("mondays", "15 3 * * 1").insert(&pool).await;
    Stored {
        timezone: Some("America/Chicago"),
        ..Stored::cron("fridays_in_chicago", "0 9 * * 5")
    }
    .insert(&pool)
    .await;

    let before = Utc::now();
    assert_eq!(realign_cron_schedules(&pool).await.unwrap(), 2);

    // Crontab's 1 is Monday: the next one, at the time the expression gives
    let mondays = next_run_at(&pool, "mondays").await;
    assert_eq!(mondays.weekday(), Weekday::Mon);
    assert_eq!((mondays.hour(), mondays.minute()), (3, 15));
    assert!(mondays > before && mondays <= Utc::now() + Duration::days(7));

    // In the schedule's own timezone
    let fridays = next_run_at(&pool, "fridays_in_chicago")
        .await
        .with_timezone(&chrono_tz::America::Chicago);
    assert_eq!(fridays.weekday(), Weekday::Fri);
    assert_eq!((fridays.hour(), fridays.minute()), (9, 0));

    // Nothing is left to move
    assert_eq!(realign_cron_schedules(&pool).await.unwrap(), 0);
    assert_eq!(next_run_at(&pool, "mondays").await, mondays);
}

#[sqlx::test(migrations = "../migrations")]
async fn test_only_enabled_cron_schedules_that_are_not_due_are_moved(pool: PgPool) {
    let overdue = Utc::now() - Duration::hours(1);
    let left_alone = [
        // Not running: whoever enables it gets a next run worked out then
        Stored {
            enabled: false,
            ..Stored::cron("disabled", "15 3 * * 1")
        },
        // Already due: the tick runs it once, as it does any overdue schedule
        Stored {
            next_run_at: overdue,
            ..Stored::cron("due", "15 3 * * 1")
        },
        // No expression to read
        Stored {
            cron: None,
            interval_seconds: Some(3600),
            ..Stored::cron("interval", "")
        },
        // An expression this version refuses, stored by one that took it
        Stored::cron("not_computable", "15 3 * * 9"),
    ];
    let mut stored = Vec::new();
    for schedule in left_alone {
        let name = schedule.name;
        stored.push((name, schedule.insert(&pool).await));
    }
    Stored::cron("stale", "15 3 * * 1").insert(&pool).await;

    // The one that cannot be computed does not stop the one that can
    assert_eq!(realign_cron_schedules(&pool).await.unwrap(), 1);

    for (name, was) in stored {
        assert_eq!(next_run_at(&pool, name).await, was, "{name}");
    }
    assert_eq!(next_run_at(&pool, "stale").await.weekday(), Weekday::Mon);
}

/// The scheduler does it when it starts, before its first tick
#[sqlx::test(migrations = "../migrations")]
async fn test_scheduler_realigns_when_it_starts(pool: PgPool) {
    let was = Stored::cron("mondays", "15 3 * * 1").insert(&pool).await;

    let shutdown = CancellationToken::new();
    let scheduler = tokio::spawn(run_scheduler(
        pool.clone(),
        SchedulerConfig {
            tick_interval: std::time::Duration::from_secs(3600),
            ..SchedulerConfig::default()
        },
        Announcer::none(),
        Some(shutdown.clone()),
    ));

    let deadline = Utc::now() + Duration::seconds(10);
    while next_run_at(&pool, "mondays").await == was && Utc::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    shutdown.cancel();
    scheduler.await.expect("scheduler stops when asked to");

    assert_eq!(next_run_at(&pool, "mondays").await.weekday(), Weekday::Mon);
}

/// A database that cannot be reached when the scheduler starts does not keep
/// it from running: the realignment is logged and the loop goes on
#[sqlx::test(migrations = "../migrations")]
async fn test_scheduler_runs_when_realigning_fails(pool: PgPool) {
    pool.close().await;
    assert!(realign_cron_schedules(&pool).await.is_err());

    let shutdown = CancellationToken::new();
    shutdown.cancel();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_scheduler(
            pool,
            SchedulerConfig::default(),
            Announcer::none(),
            Some(shutdown),
        ),
    )
    .await
    .expect("the scheduler reaches its loop and stops when asked to");
}
