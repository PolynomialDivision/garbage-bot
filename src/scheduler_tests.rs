//! When the reminder goes out, where, and when not, with `reminder_state.json` as the bot
//! leaves it: at 18:00 in Berlin for the next day's pickups, into every room, across restarts,
//! a reminder half delivered, times the bot was down, empty days and the follow-up.
//!
//! The collection day is a month ahead of today: the schedule's cache drops past dates by the
//! real clock.

use chrono::{NaiveDate, TimeZone};
use mxbot_common::{
    matrix_sdk::ruma::{event_id, TransactionId},
    schedule::Rounds,
};
use serde_json::{json, Value};

use super::*;
use crate::inbound_tests::{from, start, Garbage, ALICE, BOB, ELSEWHERE, HOUSE};

/// The collection day of these tests.
fn day() -> NaiveDate {
    reminder_now().date_naive() + chrono::Duration::days(30)
}

/// `hour:minute` in Berlin on `date`, as an instant.
fn at(date: NaiveDate, hour: u32, minute: u32) -> DateTime<chrono::Utc> {
    chrono_tz::Europe::Berlin
        .from_local_datetime(&date.and_hms_opt(hour, minute, 0).unwrap())
        .earliest()
        .unwrap()
        .to_utc()
}

/// The evening before the collection day.
fn eve(hour: u32, minute: u32) -> DateTime<chrono::Utc> {
    at(day() - chrono::Duration::days(1), hour, minute)
}

/// The bot with `file` as its reminder_state.json (read as `main` reads it), the reminder at
/// 18:00, a follow-up two hours later, given up after `lateness` minutes.
async fn with_state(file: Value, lateness: u32) -> Garbage {
    let store = std::env::temp_dir().join(format!("garbage-schedule-{}", TransactionId::new()));
    std::fs::create_dir_all(&store).unwrap();
    let path = store.join("reminder_state.json");
    std::fs::write(&path, file.to_string()).unwrap();
    let persisted = JsonFile::<PersistedState>::open(&path, IfDamaged::Quarantine)
        .await
        .unwrap()
        .read(Clone::clone);
    let garbage = start(store, persisted, |inbound| inbound).await;
    let settings = garbage.state.settings.store();
    settings.set("reminder_time", "18:00").await.unwrap();
    settings.set("followup_minutes", "120").await.unwrap();
    settings
        .set("max_lateness_minutes", &lateness.to_string())
        .await
        .unwrap();
    garbage
}

/// A restart: the state as the file has it.
async fn restart(garbage: &Garbage) {
    garbage.state.persisted.reload().await.unwrap();
}

/// The state file as JSON.
fn file(garbage: &Garbage) -> Value {
    serde_json::from_str(&std::fs::read_to_string(garbage.state.persisted.path()).unwrap()).unwrap()
}

/// What the bot posted, as (room, first line), in order.
async fn posted(garbage: &Garbage) -> Vec<(String, String)> {
    garbage
        .server
        .sent()
        .await
        .into_iter()
        .filter(|sent| sent.rel_type().is_none())
        .map(|sent| (sent.room.to_string(), sent.first_line().to_owned()))
        .collect()
}

/// The reminders posted, by room.
async fn reminders(garbage: &Garbage) -> Vec<String> {
    let mut rooms: Vec<_> = posted(garbage)
        .await
        .into_iter()
        .filter(|(_, line)| line.contains("tomorrow"))
        .map(|(room, _)| room)
        .collect();
    rooms.sort();
    rooms
}

fn cache(date: NaiveDate) -> Value {
    json!([{"date": date.to_string(), "label": "Bio"}])
}

fn both() -> Vec<String> {
    vec![ELSEWHERE.to_owned(), HOUSE.to_owned()]
}

#[tokio::test]
async fn the_reminder_goes_out_at_its_time_into_every_room_once() {
    let garbage = with_state(
        json!({
            "bsr_cache": cache(day()),
            "last_sent_date": (day() - chrono::Duration::days(7)).to_string(),
        }),
        720,
    )
    .await;
    let mut scheduler = Scheduler::new(garbage.state.clone());
    scheduler.round(eve(17, 59)).await;
    assert!(reminders(&garbage).await.is_empty());
    scheduler.round(eve(18, 0)).await;
    assert_eq!(reminders(&garbage).await, both());
    let saved = file(&garbage);
    assert_eq!(saved["last_sent_date"], day().to_string());
    assert_eq!(saved["last_checked_date"], day().to_string());
    assert_eq!(saved["pending_reminder"], Value::Null);
    assert_eq!(saved["posted"]["date"], day().to_string());
    assert_eq!(saved["posted"]["event_ids"].as_object().unwrap().len(), 2);
    scheduler.round(eve(18, 5)).await;
    // A restart in the middle of the evening posts nothing again.
    restart(&garbage).await;
    let mut restarted = Scheduler::new(garbage.state.clone());
    restarted.round(eve(19, 0)).await;
    assert_eq!(reminders(&garbage).await, both());
}

#[tokio::test]
async fn a_restart_in_the_middle_of_a_delivery_posts_only_where_it_is_missing() {
    let garbage = with_state(
        json!({
            "bsr_cache": cache(day()),
            "last_checked_date": day().to_string(),
            "pending_reminder": {
                "date": day().to_string(),
                "pickups": [{"date": day().to_string(), "label": "Bio"}],
                "sent_room_ids": [HOUSE],
                "attempt": 2,
                "created_at": eve(18, 0).to_rfc3339(),
            },
            "posted": {
                "date": day().to_string(),
                "pickups": [{"date": day().to_string(), "label": "Bio"}],
                "event_ids": {HOUSE: "$sent-before"},
                "sent_at": eve(18, 0).to_rfc3339(),
            },
        }),
        720,
    )
    .await;
    Scheduler::new(garbage.state.clone())
        .round(eve(18, 10))
        .await;
    assert_eq!(reminders(&garbage).await, [ELSEWHERE]);
    let saved = file(&garbage);
    assert_eq!(saved["last_sent_date"], day().to_string());
    assert_eq!(saved["pending_reminder"], Value::Null);
    assert_eq!(saved["posted"]["event_ids"][HOUSE], "$sent-before");
    assert!(saved["posted"]["event_ids"][ELSEWHERE].is_string());
}

#[tokio::test]
async fn a_reminder_missed_while_down_goes_out_until_midnight_and_not_after() {
    let state = json!({
        "bsr_cache": cache(day()),
        "last_sent_date": (day() - chrono::Duration::days(7)).to_string(),
    });
    let garbage = with_state(state.clone(), 720).await;
    Scheduler::new(garbage.state.clone())
        .round(eve(23, 59))
        .await;
    assert_eq!(reminders(&garbage).await, both());
    // Back at midnight: it says "tomorrow", and tomorrow is the collection day itself.
    let garbage = with_state(state, 720).await;
    let mut scheduler = Scheduler::new(garbage.state.clone());
    scheduler.round(at(day(), 0, 0)).await;
    scheduler.round(at(day(), 7, 0)).await;
    assert!(reminders(&garbage).await.is_empty());
    assert_eq!(file(&garbage)["pending_reminder"], Value::Null);
}

#[tokio::test]
async fn a_day_without_pickups_is_looked_at_again_until_its_evening_ends() {
    let garbage = with_state(
        json!({"last_sent_date": (day() - chrono::Duration::days(7)).to_string()}),
        720,
    )
    .await;
    let mut scheduler = Scheduler::new(garbage.state.clone());
    scheduler.round(eve(18, 0)).await;
    assert!(reminders(&garbage).await.is_empty());
    assert_eq!(file(&garbage)["last_checked_date"], day().to_string());
    // The schedule has a pickup for it later that evening (a source that was behind).
    garbage
        .state
        .persisted
        .change(|p| {
            p.bsr_cache = vec![Pickup {
                date: day(),
                label: "Bio".to_owned(),
            }]
        })
        .await
        .unwrap();
    scheduler.round(eve(18, 15)).await;
    assert_eq!(reminders(&garbage).await, both());
}

#[tokio::test]
async fn a_reminder_still_pending_at_midnight_expires_unsent() {
    let garbage = with_state(
        json!({
            "bsr_cache": cache(day()),
            "pending_reminder": {
                "date": day().to_string(),
                "pickups": [{"date": day().to_string(), "label": "Bio"}],
                "sent_room_ids": [HOUSE],
                "attempt": 9,
                "created_at": eve(18, 0).to_rfc3339(),
            },
        }),
        720,
    )
    .await;
    Scheduler::new(garbage.state.clone())
        .round(at(day(), 0, 0))
        .await;
    assert!(reminders(&garbage).await.is_empty());
    let saved = file(&garbage);
    assert_eq!(saved["pending_reminder"], Value::Null);
    assert_eq!(saved["last_expired_date"], day().to_string());
    assert_eq!(saved["last_sent_date"], Value::Null);
}

#[tokio::test]
async fn nobody_confirmed_two_hours_on_gets_one_follow_up_as_a_reply() {
    let garbage = with_state(
        json!({
            "bsr_cache": cache(day()),
            "last_sent_date": (day() - chrono::Duration::days(7)).to_string(),
        }),
        720,
    )
    .await;
    let mut scheduler = Scheduler::new(garbage.state.clone());
    scheduler.round(eve(18, 0)).await;
    scheduler.round(eve(19, 59)).await;
    let replies = |sent: Vec<mxbot_common::testing::Sent>| {
        let mut rooms: Vec<_> = sent
            .into_iter()
            .filter(|s| s.first_line().starts_with("⏰"))
            .map(|s| s.room.to_string())
            .collect();
        rooms.sort();
        rooms
    };
    assert!(replies(garbage.server.sent().await).is_empty());
    scheduler.round(eve(20, 0)).await;
    assert_eq!(replies(garbage.server.sent().await), both());
    let saved = file(&garbage);
    assert_eq!(saved["posted"]["followup_sent"], true);
    assert_eq!(saved["posted"]["followup_at"], json!(eve(20, 0)));
    // Once: also after a restart.
    scheduler.round(eve(20, 5)).await;
    restart(&garbage).await;
    Scheduler::new(garbage.state.clone())
        .round(eve(21, 0))
        .await;
    assert_eq!(replies(garbage.server.sent().await).len(), 2);
}

#[tokio::test]
async fn a_reminder_given_up_as_too_late_is_not_started_again_that_evening() {
    // Given up after an hour: one room still misses it at 19:01.
    let garbage = with_state(
        json!({
            "bsr_cache": cache(day()),
            "last_checked_date": day().to_string(),
            "pending_reminder": {
                "date": day().to_string(),
                "pickups": [{"date": day().to_string(), "label": "Bio"}],
                "sent_room_ids": [HOUSE],
                "attempt": 9,
                "created_at": eve(18, 0).to_rfc3339(),
            },
        }),
        60,
    )
    .await;
    let mut scheduler = Scheduler::new(garbage.state.clone());
    scheduler.round(eve(19, 1)).await;
    assert_eq!(file(&garbage)["last_expired_date"], day().to_string());
    // Later that evening, and after a restart: still nothing.
    scheduler.round(eve(19, 16)).await;
    restart(&garbage).await;
    Scheduler::new(garbage.state.clone())
        .round(eve(21, 0))
        .await;
    assert!(reminders(&garbage).await.is_empty());
    assert_eq!(file(&garbage)["pending_reminder"], Value::Null);
}

/// The follow-up is no use once the morning of the collection day has come (06:00): a bot that
/// was down overnight does not send it then, and does not send it later either. Up before
/// 06:00, it still goes out.
#[tokio::test]
async fn no_follow_up_after_six_on_the_collection_day_also_after_a_night_down() {
    let garbage = with_state(
        json!({
            "bsr_cache": cache(day()),
            "last_sent_date": (day() - chrono::Duration::days(7)).to_string(),
        }),
        720,
    )
    .await;
    let mut scheduler = Scheduler::new(garbage.state.clone());
    scheduler.round(eve(18, 0)).await;
    let follow_ups = |sent: Vec<mxbot_common::testing::Sent>| {
        sent.into_iter()
            .filter(|s| s.first_line().starts_with("⏰"))
            .count()
    };
    // Down from 19:00 until 06:30.
    restart(&garbage).await;
    let mut scheduler = Scheduler::new(garbage.state.clone());
    scheduler.round(at(day(), 6, 30)).await;
    scheduler.round(at(day(), 7, 0)).await;
    assert_eq!(follow_ups(garbage.server.sent().await), 0);

    // Up again at 05:59: it goes out.
    let early = with_state(
        json!({
            "bsr_cache": cache(day()),
            "last_sent_date": (day() - chrono::Duration::days(7)).to_string(),
        }),
        720,
    )
    .await;
    let mut scheduler = Scheduler::new(early.state.clone());
    scheduler.round(eve(18, 0)).await;
    restart(&early).await;
    let mut scheduler = Scheduler::new(early.state.clone());
    scheduler.round(at(day(), 5, 59)).await;
    assert_eq!(follow_ups(early.server.sent().await), 2);
}

/// An evening without a collection the next day is planned, not late: the status file shows
/// the next evening as due (no BotScheduledPostMissed half an hour on), no failure, nothing
/// posted, nothing given up at midnight. A pickup that comes into the schedule later that
/// evening still gets its reminder.
#[tokio::test]
async fn an_evening_without_a_collection_shows_the_next_evening_as_due() {
    use mxbot_common::supervise::{report, snapshot, Outcome as Round};
    let name = "garbage reminder without a collection under test";
    let status = || {
        snapshot()
            .into_iter()
            .find(|t| t.name == name)
            .expect("listed")
    };
    let next_evening = || Some(std::time::SystemTime::from(at(day(), 18, 0)));
    let garbage = with_state(
        json!({"last_sent_date": (day() - chrono::Duration::days(7)).to_string()}),
        720,
    )
    .await;
    let mut scheduler = Scheduler::reporting(garbage.state.clone(), &report(name));
    scheduler.round(eve(18, 0)).await;
    scheduler.round(eve(18, 15)).await;
    scheduler.round(eve(18, 45)).await;
    assert!(posted(&garbage).await.is_empty());
    let t = status();
    assert_eq!(t.next_due, next_evening());
    assert_eq!(t.last_outcome, Some(Round::Idle));
    assert_eq!((t.failed_total, t.gave_up_total), (0, 0));

    // Midnight ends that evening with nothing: no give-up, the next evening still due.
    let quiet = with_state(
        json!({"last_sent_date": (day() - chrono::Duration::days(7)).to_string()}),
        720,
    )
    .await;
    let other = "garbage reminder at midnight under test";
    let mut at_midnight = Scheduler::reporting(quiet.state.clone(), &report(other));
    at_midnight.round(eve(18, 0)).await;
    at_midnight.round(eve(23, 50)).await;
    at_midnight.round(at(day(), 0, 0)).await;
    let t = snapshot().into_iter().find(|t| t.name == other).unwrap();
    assert_eq!((t.failed_total, t.gave_up_total), (0, 0));
    assert_eq!(t.next_due, next_evening());
    assert!(posted(&quiet).await.is_empty());

    // The schedule has a pickup for the next day later that evening: the reminder goes out.
    garbage
        .state
        .persisted
        .change(|p| {
            p.bsr_cache = vec![Pickup {
                date: day(),
                label: "Bio".to_owned(),
            }]
        })
        .await
        .unwrap();
    scheduler.round(eve(21, 0)).await;
    assert_eq!(reminders(&garbage).await, both());
    let t = status();
    assert_eq!(t.last_outcome, Some(Round::Ok));
    assert_eq!(t.next_due, next_evening());
}

/// `reminder_state.json` as the image before this one leaves it, every field set: the
/// reminder for the collection day sent to the house room at 18:00 and still on its way to the
/// other one, Alice's ✅ on it, its follow-up sent at 20:00, a reminder given up two weeks
/// ago, both schedules cached and the schedule ID looked up.
fn every_field() -> Value {
    let pickups = json!([{"date": day().to_string(), "label": "Bio"}]);
    json!({
        "bsr_cache": cache(day()),
        "br_cache": [{"date": day().to_string(), "label": "Paper"}],
        "last_checked_date": day().to_string(),
        "last_sent_date": (day() - chrono::Duration::days(7)).to_string(),
        "last_expired_date": (day() - chrono::Duration::days(14)).to_string(),
        "pending_reminder": {
            "date": day().to_string(),
            "pickups": pickups,
            "sent_room_ids": [HOUSE],
            "attempt": 3,
            "created_at": eve(18, 0),
        },
        "posted": {
            "date": day().to_string(),
            "pickups": pickups,
            "event_ids": {HOUSE: "$sent-before"},
            "sent_at": eve(18, 0),
            "confirmations": [{
                "user_id": ALICE,
                "name": "Alice",
                "at": eve(20, 5),
                "reaction_ids": ["$tap-alice"],
            }],
            "followup_sent": true,
            "followup_at": eve(20, 0),
            "followup_event_ids": {HOUSE: "$followup-before"},
        },
        "bsr_lookup": {
            "address": {"street": "Example Street", "number": "1", "plz": "12345"},
            "schedule_id": "schedule-1",
        },
    })
}

#[tokio::test]
async fn a_state_file_with_every_field_the_image_before_wrote_is_carried_on() {
    // every field is one the image before knows, and set
    let file_before = every_field();
    let parsed: PersistedState = serde_json::from_value(file_before.clone()).unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), file_before);

    let garbage = with_state(file_before, 720).await;
    Scheduler::new(garbage.state.clone())
        .round(eve(20, 10))
        .await;
    // only where it was missing, and no second follow-up
    assert_eq!(reminders(&garbage).await, [ELSEWHERE]);
    assert_eq!(posted(&garbage).await.len(), 1);
    let saved = file(&garbage);
    assert_eq!(saved["pending_reminder"], Value::Null);
    assert_eq!(saved["last_sent_date"], day().to_string());
    assert_eq!(saved["posted"]["event_ids"][HOUSE], "$sent-before");
    assert!(saved["posted"]["event_ids"][ELSEWHERE].is_string());
    assert_eq!(saved["posted"]["followup_sent"], true);
    assert_eq!(
        saved["posted"]["followup_event_ids"][HOUSE],
        "$followup-before"
    );

    // Bob's ✅ on the reminder posted before counts; Alice takes hers back by its ID
    garbage
        .deliver(
            HOUSE,
            vec![from(HOUSE, BOB)
                .reaction(event_id!("$sent-before"), "✅")
                .event_id(event_id!("$tap-bob"))
                .into_raw_sync()],
        )
        .await;
    garbage
        .deliver(
            HOUSE,
            vec![from(HOUSE, ALICE)
                .redaction(event_id!("$tap-alice"))
                .event_id(event_id!("$untap-alice"))
                .into_raw_sync()],
        )
        .await;
    let confirmed: Vec<Value> = file(&garbage)["posted"]["confirmations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["user_id"].clone())
        .collect();
    assert_eq!(confirmed, [BOB]);
    let saved = file(&garbage);
    assert_eq!(
        saved["last_expired_date"],
        (day() - chrono::Duration::days(14)).to_string()
    );
    assert_eq!(saved["bsr_lookup"]["schedule_id"], "schedule-1");
    assert_eq!(saved["br_cache"][0]["label"], "Paper");

    // a restart: nothing posted again
    restart(&garbage).await;
    Scheduler::new(garbage.state.clone())
        .round(eve(20, 30))
        .await;
    assert_eq!(posted(&garbage).await.len(), 1);
}
