//! What reaches the bot and what it answers, against the mock homeserver.

use super::*;
use crate::tests::load_persisted_state;
use mxbot_common::{
    matrix_sdk::ruma::{
        event_id, events::room::message::RoomMessageEventContentWithoutRelation,
        events::AnySyncTimelineEvent, owned_event_id, serde::Raw, MilliSecondsSinceUnixEpoch,
        RoomId, UserId,
    },
    testing::{deliver, events, security, Homeserver},
};
use serde_json::{json, Value};

pub(crate) const HOUSE: &str = "!house:example.org";
pub(crate) const ELSEWHERE: &str = "!elsewhere:example.org";
const ADMIN_DM: &str = "!admin-dm:example.org";
const ADMIN: &str = "@admin:example.org";
pub(crate) const ALICE: &str = "@alice:example.org";
pub(crate) const BOB: &str = "@bob:example.org";
const CAROL: &str = "@carol:example.org";

pub(crate) struct Garbage {
    pub(crate) server: Homeserver,
    pub(crate) state: BotState,
    pub(crate) inbound: mxbot_common::dispatch::Inbound,
    pub(crate) store: PathBuf,
}

impl Drop for Garbage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.store);
    }
}

fn room(id: &str) -> &RoomId {
    <&RoomId>::try_from(id).unwrap()
}

/// The bot in the house room, another room and an admin's direct chat, with a reminder for
/// tomorrow posted in the house room as `$reminder`, receiving as `main` does.
async fn garbage_bot() -> Garbage {
    garbage_bot_with(|inbound| inbound).await
}

/// [`garbage_bot`], its pipeline started through `first` (a clock for its ledger's first start).
async fn garbage_bot_with(first: impl FnOnce(InboundBuilder) -> InboundBuilder) -> Garbage {
    let store = std::env::temp_dir().join(format!("garbage-inbound-{}", TransactionId::new()));
    let tomorrow = reminder_now().date_naive() + chrono::Duration::days(1);
    let persisted = PersistedState {
        posted: Some(PostedReminder {
            date: tomorrow,
            pickups: vec![Pickup {
                date: tomorrow,
                label: "Bio".to_owned(),
            }],
            event_ids: HashMap::from([(HOUSE.to_owned(), "$reminder".to_owned())]),
            sent_at: reminder_now_utc(),
            confirmations: Vec::new(),
            followup_sent: false,
            followup_at: None,
            followup_event_ids: HashMap::new(),
        }),
        ..PersistedState::default()
    };
    start(store, persisted, first).await
}

/// The bot with `persisted` (its reminder state) in `store`, joined as [`garbage_bot`] says,
/// after its first sync as `main` runs it (what it brought handled: the pipeline caught up).
pub(crate) async fn start(
    store: PathBuf,
    persisted: PersistedState,
    first: impl FnOnce(InboundBuilder) -> InboundBuilder,
) -> Garbage {
    let garbage = started_away(store, persisted, first).await;
    garbage.deliver(HOUSE, Vec::new()).await;
    tokio::time::timeout(Duration::from_secs(5), garbage.inbound.wait_caught_up())
        .await
        .expect("caught up");
    garbage
}

/// [`start`] before its first sync: what happened while the bot was away is not all in yet.
pub(crate) async fn started_away(
    store: PathBuf,
    persisted: PersistedState,
    first: impl FnOnce(InboundBuilder) -> InboundBuilder,
) -> Garbage {
    let server = Homeserver::new().await;
    let bot = server
        .start_bot(
            &store,
            &security(
                "admin_users = [\"@admin:example.org\"]\nallowed_rooms = \"all\"\n[admin_dm]\nrequire_encryption = false",
            ),
        )
        .await
        .unwrap();
    server.join(&bot, room(HOUSE)).await;
    server.join(&bot, room(ELSEWHERE)).await;
    server
        .admin_dm(&bot, room(ADMIN_DM), &UserId::parse(ADMIN).unwrap())
        .await;
    server.accept_sends().await;
    let settings = Settings::load(
        store.join("settings.json"),
        ReminderSettings {
            reminder_time: TimeOfDay {
                hour: 20,
                minute: 0,
            },
            max_lateness_minutes: 120,
            followup_minutes: 0,
        },
    )
    .await
    .unwrap();
    // the file as `main` opens it
    let path = store.join("reminder_state.json");
    mxbot_common::persist::save_json_atomic(&path, &persisted)
        .await
        .unwrap();
    let persisted = JsonFile::open(path, IfDamaged::Quarantine).await.unwrap();
    let live = open_live(&bot, &store, &persisted).await;
    let state = BotState {
        bot,
        bsr_schedule_id: Arc::new(Mutex::new(None)),
        bsr_address: None,
        berlin_recycling_creds: None,
        waste_labels: HashMap::new(),
        waste_colors: HashMap::new(),
        settings,
        http: http_client(),
        live,
        persisted,
        bsr_health: Arc::new(Mutex::new(SourceHealth::default())),
        br_health: Arc::new(Mutex::new(SourceHealth::default())),
    };
    let inbound = first(inbound(&state)).start().await.unwrap();
    Garbage {
        server,
        state,
        inbound,
        store,
    }
}

/// The live messages as `main` opens them, one try per round (a restart: opened again).
async fn open_live(
    bot: &Bot,
    store: &Path,
    persisted: &JsonFile<PersistedState>,
) -> Live<Reminders> {
    use mxbot_common::outbox::{json::JsonStore, Outbox, Policy};
    let outbox = Outbox::new(
        "reminder edits",
        JsonStore::open(store.join("live-outbox.json")).unwrap(),
    )
    .with_policy(Policy {
        retry: send::Retry::default().attempts(1),
        backoff: Duration::ZERO,
        ..Policy::default()
    });
    outbox.reconcile().await.unwrap();
    let reminders = Reminders {
        persisted: persisted.clone(),
        waste_colors: HashMap::new(),
    };
    Live::new(bot.client.clone(), reminders, outbox)
}

impl Garbage {
    /// `events` in `room`, one sync, handled.
    pub(crate) async fn deliver(&self, room_id: &str, events: Vec<Raw<AnySyncTimelineEvent>>) {
        deliver(
            self.server.server(),
            &self.state.bot.client,
            &self.inbound,
            room(room_id),
            events,
        )
        .await;
    }

    /// What the bot sent, as (room, first line, relation type), sorted (the order of one
    /// sync's answers is not what the test is about).
    async fn sent(&self) -> Vec<(String, String, String)> {
        let mut sent: Vec<_> = self
            .server
            .sent()
            .await
            .into_iter()
            .map(|sent| {
                (
                    sent.room.to_string(),
                    sent.first_line().to_owned(),
                    sent.rel_type().unwrap_or("-").to_owned(),
                )
            })
            .collect();
        sent.sort();
        sent
    }

    /// Who confirmed the reminder, in order.
    async fn confirmed(&self) -> Vec<String> {
        let posted = self.state.persisted.read(|p| p.posted.clone()).unwrap();
        posted
            .confirmations
            .iter()
            .map(|c| c.user_id.clone())
            .collect()
    }

    async fn confirmations(&self) -> usize {
        self.state
            .persisted
            .read(|p| p.posted.as_ref().unwrap().confirmations.len())
    }
}

pub(crate) fn from(
    room_id: &str,
    sender: &str,
) -> mxbot_common::testing::sdk_test::event_factory::EventFactory {
    events(room(room_id), &UserId::parse(sender).unwrap())
}

fn line(room: &str, first: &str, rel: &str) -> (String, String, String) {
    (room.to_owned(), first.to_owned(), rel.to_owned())
}

const VERSION: &str = concat!("🗑️ garbage-bot v", env!("CARGO_PKG_VERSION"));

#[tokio::test]
async fn what_the_bot_answers_and_counts_and_what_not() {
    let garbage = garbage_bot().await;
    let own = garbage.state.bot.user_id.to_string();
    let alice = from(HOUSE, ALICE);
    let two_days_ago = from(HOUSE, ALICE)
        .server_ts(u64::from(MilliSecondsSinceUnixEpoch::now().0) - 2 * 24 * 3600 * 1000);
    garbage
        .deliver(
            HOUSE,
            vec![
                alice
                    .text_msg("!garbage version")
                    .event_id(event_id!("$version"))
                    .into_raw_sync(),
                from(HOUSE, &own)
                    .text_msg("!garbage version")
                    .event_id(event_id!("$own"))
                    .into_raw_sync(),
                alice
                    .text_msg("* !garbage version")
                    .edit(
                        event_id!("$version"),
                        RoomMessageEventContentWithoutRelation::text_plain("!garbage version"),
                    )
                    .event_id(event_id!("$edit"))
                    .into_raw_sync(),
                alice
                    .text_msg("> <@bob:example.org> !garbage version\n\n!garbage version")
                    .event_id(event_id!("$reply"))
                    .into_raw_sync(),
                alice
                    .notice("!garbage version")
                    .event_id(event_id!("$notice"))
                    .into_raw_sync(),
                two_days_ago
                    .text_msg("!garbage help")
                    .event_id(event_id!("$old"))
                    .into_raw_sync(),
                alice
                    .text_msg("!garbage refresh")
                    .event_id(event_id!("$refresh"))
                    .into_raw_sync(),
                alice
                    .reaction(event_id!("$reminder"), "👍")
                    .event_id(event_id!("$thumb"))
                    .into_raw_sync(),
                alice
                    .reaction(event_id!("$version"), "✅")
                    .event_id(event_id!("$elsewhere-check"))
                    .into_raw_sync(),
            ],
        )
        .await;
    assert_eq!(
        garbage.sent().await,
        [
            line(HOUSE, "⛔ Only admins can do that.", "-"),
            line(HOUSE, "🗑️ Garbage commands", "-"),
            line(HOUSE, VERSION, "-"),
        ]
    );
    assert_eq!(garbage.confirmations().await, 0);

    // ✅ on the reminder: counted, the reminder edited; the bot's own ✅ is not
    garbage
        .deliver(
            HOUSE,
            vec![alice
                .reaction(event_id!("$reminder"), "✅")
                .event_id(event_id!("$check"))
                .into_raw_sync()],
        )
        .await;
    garbage
        .deliver(
            HOUSE,
            vec![from(HOUSE, &own)
                .reaction(event_id!("$reminder"), "✅")
                .event_id(event_id!("$seed"))
                .into_raw_sync()],
        )
        .await;
    assert_eq!(garbage.confirmations().await, 1);
    let edits = |sent: Vec<(String, String, String)>| {
        sent.into_iter()
            .filter(|(_, _, rel)| rel == "m.replace")
            .count()
    };
    assert_eq!(edits(garbage.sent().await), 1);

    // taken back: the confirmation goes, the reminder is edited again
    garbage
        .deliver(
            HOUSE,
            vec![alice
                .redaction(event_id!("$check"))
                .event_id(event_id!("$uncheck"))
                .into_raw_sync()],
        )
        .await;
    assert_eq!(garbage.confirmations().await, 0);
    assert_eq!(edits(garbage.sent().await), 2);

    // commands work in any room the bot is in, an admin's direct chat too
    garbage
        .deliver(
            ELSEWHERE,
            vec![from(ELSEWHERE, ALICE)
                .text_msg("!garbage version")
                .event_id(event_id!("$else"))
                .into_raw_sync()],
        )
        .await;
    garbage
        .deliver(
            ADMIN_DM,
            vec![
                from(ADMIN_DM, ADMIN)
                    .text_msg("!garbage version")
                    .event_id(event_id!("$dm"))
                    .into_raw_sync(),
                from(ADMIN_DM, ADMIN)
                    .text_msg("!admin status")
                    .event_id(event_id!("$console"))
                    .into_raw_sync(),
                from(ADMIN_DM, ALICE)
                    .text_msg("!garbage version")
                    .event_id(event_id!("$guest"))
                    .into_raw_sync(),
            ],
        )
        .await;
    let answers: Vec<_> = garbage
        .sent()
        .await
        .into_iter()
        .filter(|(room, _, _)| room != HOUSE)
        .collect();
    assert_eq!(
        answers,
        [
            line(ADMIN_DM, VERSION, "-"),
            line(ADMIN_DM, VERSION, "-"),
            line(ADMIN_DM, "🤖 test-bot 0.0.0", "-"),
            line(ELSEWHERE, VERSION, "-"),
        ]
    );
}

/// The edits the bot sent, as (target, first line of the new text, its `m.mentions`, the
/// edit's own `m.mentions`), in order.
fn edits(sent: &[mxbot_common::testing::Sent]) -> Vec<(String, String, Value, Value)> {
    sent.iter()
        .filter(|s| s.rel_type() == Some("m.replace"))
        .map(|s| {
            let new = &s.content["m.new_content"];
            (
                s.relates_to().unwrap().to_owned(),
                new["body"]
                    .as_str()
                    .unwrap()
                    .lines()
                    .last()
                    .unwrap()
                    .to_owned(),
                new["m.mentions"].clone(),
                s.content["m.mentions"].clone(),
            )
        })
        .collect()
}

/// A reminder and its follow-up posted by the image before the update, as its state file has
/// them: a ✅ edits both in place, a second ✅ of the same person or taking that one back edits
/// nothing, taking the last one back edits both back; quietly (`@room` was there already).
/// The state file keeps its format.
#[tokio::test]
async fn the_reminder_and_its_follow_up_are_edited_in_place_after_an_update() {
    let store = std::env::temp_dir().join(format!("garbage-inbound-{}", TransactionId::new()));
    std::fs::create_dir_all(&store).unwrap();
    let tomorrow = reminder_now().date_naive() + chrono::Duration::days(1);
    // as the image before this one wrote it
    let old = format!(
        r#"{{"bsr_cache":[],"br_cache":[],"last_checked_date":"{tomorrow}","last_sent_date":"{tomorrow}","last_expired_date":null,"pending_reminder":null,"posted":{{"date":"{tomorrow}","pickups":[{{"date":"{tomorrow}","label":"Bio"}}],"event_ids":{{"{HOUSE}":"$reminder"}},"sent_at":"2026-11-29T19:00:00Z","confirmations":[],"followup_sent":true,"followup_at":"2026-11-29T21:00:00Z","followup_event_ids":{{"{HOUSE}":"$followup"}}}},"bsr_lookup":null}}"#
    );
    std::fs::write(store.join("reminder_state.json"), old).unwrap();
    let persisted = load_persisted_state(&store.join("reminder_state.json")).await;
    let garbage = start(store.clone(), persisted, |inbound| inbound).await;
    let alice = from(HOUSE, ALICE);
    let quiet = json!({"room": true});

    garbage
        .deliver(
            HOUSE,
            vec![alice
                .reaction(event_id!("$reminder"), "✅")
                .event_id(event_id!("$check"))
                .into_raw_sync()],
        )
        .await;
    let sent = garbage.server.sent().await;
    let done = edits(&sent);
    assert_eq!(done.len(), 2, "{done:?}");
    assert_eq!(done[0].0, "$reminder");
    assert!(done[0].1.starts_with("✅ Done by alice ("), "{}", done[0].1);
    assert_eq!((&done[0].2, &done[0].3), (&quiet, &json!({})));
    assert_eq!(done[1].0, "$followup");
    assert!(
        done[1].1.starts_with("✅ Bins are out. Thanks, alice ("),
        "{}",
        done[1].1
    );
    assert_eq!((&done[1].2, &done[1].3), (&quiet, &json!({})));

    // a second tick of hers, and taking that one back: nothing to change
    garbage
        .deliver(
            HOUSE,
            vec![
                alice
                    .reaction(event_id!("$reminder"), "✔️")
                    .event_id(event_id!("$again"))
                    .into_raw_sync(),
                alice
                    .redaction(event_id!("$again"))
                    .event_id(event_id!("$unagain"))
                    .into_raw_sync(),
            ],
        )
        .await;
    assert_eq!(edits(&garbage.server.sent().await).len(), 2);

    // her last one taken back: both read as before
    garbage
        .deliver(
            HOUSE,
            vec![alice
                .redaction(event_id!("$check"))
                .event_id(event_id!("$uncheck"))
                .into_raw_sync()],
        )
        .await;
    let back = edits(&garbage.server.sent().await)[2..].to_vec();
    assert_eq!(
        back.iter()
            .map(|(target, line, _, _)| (target.as_str(), line.as_str()))
            .collect::<Vec<_>>(),
        [
            ("$reminder", "👉 Tap ✅ when done."),
            ("$followup", "👉 Tap ✅ on the reminder once they're out."),
        ]
    );
    assert_eq!((&back[0].2, &back[0].3), (&quiet, &json!({})));
    assert_eq!((&back[1].2, &back[1].3), (&quiet, &json!({})));
    // no new message, no new button
    assert!(garbage
        .server
        .sent()
        .await
        .iter()
        .all(|s| s.rel_type() == Some("m.replace")));

    // the file keeps its format: where the messages are, who confirmed
    let file: Value =
        serde_json::from_str(&std::fs::read_to_string(store.join("reminder_state.json")).unwrap())
            .unwrap();
    assert_eq!(file["posted"]["event_ids"], json!({HOUSE: "$reminder"}));
    assert_eq!(
        file["posted"]["followup_event_ids"],
        json!({HOUSE: "$followup"})
    );
    assert_eq!(file["posted"]["confirmations"], json!([]));
}

/// A ✅ while the homeserver restarts: counted, and the reminder shows it once the server is
/// back, also when the bot restarted meanwhile (before: the edit was lost after its tries).
#[tokio::test]
async fn a_tick_while_the_homeserver_is_away_shows_on_the_reminder_once_it_is_back() {
    let garbage = garbage_bot().await;
    let away = mxbot_common::testing::Away::default();
    away.set(true);
    mxbot_common::testing::wiremock::Mock::given(
        mxbot_common::testing::wiremock::matchers::path_regex(r"/send/m\.room\.message/"),
    )
    .respond_with(away.clone())
    .with_priority(1)
    .mount(garbage.server.server().server())
    .await;
    garbage
        .deliver(
            HOUSE,
            vec![from(HOUSE, ALICE)
                .reaction(event_id!("$reminder"), "✅")
                .event_id(event_id!("$check"))
                .into_raw_sync()],
        )
        .await;
    assert_eq!(garbage.confirmed().await, [ALICE]);
    // tried, refused
    let tried = garbage.server.sent().await.len();
    assert!(!edits(&garbage.server.sent().await).is_empty());
    away.set(false);

    // the bot restarts; the server is back
    let live = open_live(&garbage.state.bot, &garbage.store, &garbage.state.persisted).await;
    live.deliver().await.unwrap();
    let done = edits(&garbage.server.sent().await[tried..]);
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(done[0].0, "$reminder");
    assert!(done[0].1.starts_with("✅ Done by alice ("), "{}", done[0].1);
    live.deliver().await.unwrap();
    assert_eq!(
        edits(&garbage.server.sent().await[tried..]).len(),
        1,
        "once"
    );
}

#[tokio::test]
async fn a_command_the_server_sends_twice_is_answered_once() {
    let garbage = garbage_bot().await;
    let asked = || {
        from(HOUSE, ALICE)
            .text_msg("!garbage version")
            .event_id(event_id!("$asked"))
            .into_raw_sync()
    };
    garbage.deliver(HOUSE, vec![asked()]).await;
    garbage.deliver(HOUSE, vec![asked()]).await;
    assert_eq!(garbage.sent().await, [line(HOUSE, VERSION, "-")]);
}

/// A ✅ on the reminder `minutes_ago`, as `/relations` returns it.
fn tick(
    sender: &str,
    id: &str,
    minutes_ago: u64,
) -> Raw<mxbot_common::matrix_sdk::ruma::events::AnyTimelineEvent> {
    let now = u64::from(MilliSecondsSinceUnixEpoch::now().0);
    events(room(HOUSE), &UserId::parse(sender).unwrap())
        .server_ts(now - minutes_ago * 60_000)
        .reaction(event_id!("$reminder"), "✅")
        .event_id(OwnedEventId::try_from(id).unwrap())
        .into_raw_timeline()
}

#[tokio::test]
async fn ticks_given_while_the_bot_was_away_or_in_a_gap_are_counted_once() {
    use mxbot_common::matrix_sdk::test_utils::mocks::RoomRelationsResponseTemplate;
    // the update two hours ago (the ledger's first start), then the bot was down an hour
    let garbage = garbage_bot_with(|inbound| {
        inbound.clock(|| std::time::SystemTime::now() - Duration::from_secs(2 * 3600))
    })
    .await;
    garbage.inbound.settled().await;
    garbage.inbound.abort();
    let relations = |ticks: Vec<_>| {
        garbage
            .server
            .server()
            .mock_room_relations()
            // the bot logs in with the test homeserver's token, not the SDK mock's default
            .expect_any_access_token()
            .match_target_event(owned_event_id!("$reminder"))
            .ok(RoomRelationsResponseTemplate::default().events(ticks))
            .mock_once()
    };
    relations(vec![tick(ALICE, "$alice", 60), tick(BOB, "$bob", 180)])
        .mount()
        .await;
    let inbound = inbound(&garbage.state).start().await.unwrap();
    inbound.settled().await;
    // Alice's while it was down counts; Bob's from before the update is the old image's
    assert_eq!(garbage.confirmed().await, [ALICE]);
    // a gap: Carol's tick in it counts, Alice's is not counted again
    relations(vec![
        tick(CAROL, "$carol", 1),
        tick(ALICE, "$alice", 60),
        tick(BOB, "$bob", 180),
    ])
    .mount()
    .await;
    mxbot_common::testing::deliver_after_gap(
        garbage.server.server(),
        &garbage.state.bot.client,
        &inbound,
        room(HOUSE),
        "before-the-gap",
        vec![],
    )
    .await;
    assert_eq!(garbage.confirmed().await, [ALICE, CAROL]);
    // the same tick once more, live: still once
    deliver(
        garbage.server.server(),
        &garbage.state.bot.client,
        &inbound,
        room(HOUSE),
        vec![events(room(HOUSE), &UserId::parse(CAROL).unwrap())
            .reaction(event_id!("$reminder"), "✅")
            .event_id(event_id!("$carol"))
            .into_raw_sync()],
    )
    .await;
    assert_eq!(garbage.confirmed().await, [ALICE, CAROL]);
    let posted = garbage.state.persisted.read(|p| p.posted.clone()).unwrap();
    assert!(posted
        .confirmations
        .iter()
        .all(|c| c.reaction_ids.len() == 1));
}

/// What each spelling of a command gets as an answer (its first line), from a resident and
/// from an admin, through the pipeline.
#[tokio::test]
async fn every_command_and_its_misspellings_get_the_same_answer() {
    let garbage = garbage_bot().await;
    let corpus: &[&str] = &[
        "!garbage",
        "!Garbage",
        "!GARBAGE",
        "\n !garbage \n",
        "!garbage next",
        "!garbage   next  ",
        "!Garbage Next",
        "!garbage\tnext",
        "!garbage\nweek",
        "!garbage week",
        "!garbage WEEK",
        "!garbage status",
        "!garbage refresh",
        "!garbage Refresh",
        "!garbage refresh now",
        "!garbage version",
        "!garbage version 2",
        "!garbage help",
        "!garbage HELP",
        "!garbage ?",
        "!garbage next week",
        "!garbage next-per-type",
        "!garbage nxt",
        "!garbage 🗑️",
        "garbage",
        "garbage next",
        "!garbag",
        "!garbages next",
        "!garbage-next",
        "x !garbage",
        "!next",
        "!help",
        "!admin",
        "> <@a:x> !garbage\n\n!garbage",
        "> <@a:x> hi\n\n!garbage version",
    ];
    let mut got = Vec::new();
    for (n, body) in corpus.iter().enumerate() {
        for (who, sender) in [("resident", ALICE), ("admin", ADMIN)] {
            let before = garbage.server.sent().await.len();
            garbage
                .deliver(
                    HOUSE,
                    vec![from(HOUSE, sender)
                        .text_msg(*body)
                        .event_id(OwnedEventId::try_from(format!("$c{n}{who}")).unwrap())
                        .into_raw_sync()],
                )
                .await;
            let sent = garbage.server.sent().await;
            let answer = sent[before..]
                .iter()
                .map(|s| s.first_line().to_owned())
                .collect::<Vec<_>>()
                .join(" | ");
            got.push(format!("{who} {body:?} => {answer}"));
        }
    }
    let want: &[&str] = &[
        r#"resident "!garbage" => 🤷 No upcoming pickups found."#,
        r#"admin "!garbage" => 🤷 No upcoming pickups found."#,
        r#"resident "!Garbage" => 🤷 No upcoming pickups found."#,
        r#"admin "!Garbage" => 🤷 No upcoming pickups found."#,
        r#"resident "!GARBAGE" => 🤷 No upcoming pickups found."#,
        r#"admin "!GARBAGE" => 🤷 No upcoming pickups found."#,
        r#"resident "\n !garbage \n" => 🤷 No upcoming pickups found."#,
        r#"admin "\n !garbage \n" => 🤷 No upcoming pickups found."#,
        r#"resident "!garbage next" => 🤷 No upcoming pickups found."#,
        r#"admin "!garbage next" => 🤷 No upcoming pickups found."#,
        r#"resident "!garbage   next  " => 🤷 No upcoming pickups found."#,
        r#"admin "!garbage   next  " => 🤷 No upcoming pickups found."#,
        r#"resident "!Garbage Next" => 🤷 No upcoming pickups found."#,
        r#"admin "!Garbage Next" => 🤷 No upcoming pickups found."#,
        r#"resident "!garbage\tnext" => 🤷 No upcoming pickups found."#,
        r#"admin "!garbage\tnext" => 🤷 No upcoming pickups found."#,
        r#"resident "!garbage\nweek" => 🤷 No upcoming pickups found."#,
        r#"admin "!garbage\nweek" => 🤷 No upcoming pickups found."#,
        r#"resident "!garbage week" => 🤷 No upcoming pickups found."#,
        r#"admin "!garbage week" => 🤷 No upcoming pickups found."#,
        r#"resident "!garbage WEEK" => 🤷 No upcoming pickups found."#,
        r#"admin "!garbage WEEK" => 🤷 No upcoming pickups found."#,
        r#"resident "!garbage status" => 🩺 Garbage status"#,
        r#"admin "!garbage status" => 🩺 Garbage status"#,
        r#"resident "!garbage refresh" => ⛔ Only admins can do that."#,
        r#"admin "!garbage refresh" => 🩺 Garbage status"#,
        r#"resident "!garbage Refresh" => ⛔ Only admins can do that."#,
        r#"admin "!garbage Refresh" => 🩺 Garbage status"#,
        r#"resident "!garbage refresh now" => 🗑️ Garbage commands"#,
        r#"admin "!garbage refresh now" => 🗑️ Garbage commands"#,
        r#"resident "!garbage version" => 🗑️ garbage-bot v0.1.0"#,
        r#"admin "!garbage version" => 🗑️ garbage-bot v0.1.0"#,
        r#"resident "!garbage version 2" => 🗑️ Garbage commands"#,
        r#"admin "!garbage version 2" => 🗑️ Garbage commands"#,
        r#"resident "!garbage help" => 🗑️ Garbage commands"#,
        r#"admin "!garbage help" => 🗑️ Garbage commands"#,
        r#"resident "!garbage HELP" => 🗑️ Garbage commands"#,
        r#"admin "!garbage HELP" => 🗑️ Garbage commands"#,
        r#"resident "!garbage ?" => 🗑️ Garbage commands"#,
        r#"admin "!garbage ?" => 🗑️ Garbage commands"#,
        r#"resident "!garbage next week" => 🗑️ Garbage commands"#,
        r#"admin "!garbage next week" => 🗑️ Garbage commands"#,
        r#"resident "!garbage next-per-type" => 🗑️ Garbage commands"#,
        r#"admin "!garbage next-per-type" => 🗑️ Garbage commands"#,
        r#"resident "!garbage nxt" => 🗑️ Garbage commands"#,
        r#"admin "!garbage nxt" => 🗑️ Garbage commands"#,
        r#"resident "!garbage 🗑\u{fe0f}" => 🗑️ Garbage commands"#,
        r#"admin "!garbage 🗑\u{fe0f}" => 🗑️ Garbage commands"#,
        r#"resident "garbage" => "#,
        r#"admin "garbage" => "#,
        r#"resident "garbage next" => "#,
        r#"admin "garbage next" => "#,
        r#"resident "!garbag" => "#,
        r#"admin "!garbag" => "#,
        r#"resident "!garbages next" => "#,
        r#"admin "!garbages next" => "#,
        r#"resident "!garbage-next" => "#,
        r#"admin "!garbage-next" => "#,
        r#"resident "x !garbage" => "#,
        r#"admin "x !garbage" => "#,
        r#"resident "!next" => "#,
        r#"admin "!next" => "#,
        r#"resident "!help" => "#,
        r#"admin "!help" => "#,
        r#"resident "!admin" => "#,
        r#"admin "!admin" => 🔒 Admin commands only work in a direct chat with me."#,
        r#"resident "> <@a:x> !garbage\n\n!garbage" => "#,
        r#"admin "> <@a:x> !garbage\n\n!garbage" => "#,
        r#"resident "> <@a:x> hi\n\n!garbage version" => "#,
        r#"admin "> <@a:x> hi\n\n!garbage version" => "#,
    ];
    assert_eq!(got, want);
}

/// The bot was down when the follow-up fell due, and Alice ticked ✅ meanwhile: it says nobody
/// confirmed only once it has heard what happened while it was away (here: nothing until its
/// first sync, the reading back slow), and then it does not, because Alice did.
#[tokio::test]
async fn no_nobody_confirmed_before_the_ticks_given_while_the_bot_was_away_are_in() {
    use mxbot_common::testing::wiremock::{matchers, Mock, ResponseTemplate};
    let store = std::env::temp_dir().join(format!("garbage-inbound-{}", TransactionId::new()));
    let tomorrow = reminder_now().date_naive() + chrono::Duration::days(1);
    let persisted = PersistedState {
        posted: Some(PostedReminder {
            date: tomorrow,
            pickups: vec![Pickup {
                date: tomorrow,
                label: "Bio".to_owned(),
            }],
            event_ids: HashMap::from([(HOUSE.to_owned(), "$reminder".to_owned())]),
            // the follow-up two hours on was due an hour ago
            sent_at: reminder_now_utc() - chrono::Duration::hours(3),
            confirmations: Vec::new(),
            followup_sent: false,
            followup_at: None,
            followup_event_ids: HashMap::new(),
        }),
        ..PersistedState::default()
    };
    let garbage = started_away(store, persisted, |inbound| {
        inbound.clock(|| std::time::SystemTime::now() - Duration::from_secs(4 * 3600))
    })
    .await;
    Mock::given(matchers::method("GET"))
        .and(matchers::path_regex(r"/relations/"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"chunk": [tick(ALICE, "$alice", 30)]}))
                .set_delay(Duration::from_millis(500)),
        )
        .mount(garbage.server.server())
        .await;
    garbage
        .state
        .settings
        .store()
        .set("followup_minutes", "120")
        .await
        .unwrap();
    let follow_ups = |sent: Vec<mxbot_common::testing::Sent>| {
        sent.into_iter()
            .filter(|s| s.first_line().starts_with("⏰"))
            .count()
    };
    let mut scheduler = crate::schedule::Scheduler::new(garbage.state.clone());
    // up, not synced yet (the homeserver away, or just slow): the follow-up waits
    let next = mxbot_common::schedule::Rounds::round(&mut scheduler, chrono::Utc::now()).await;
    assert_eq!(follow_ups(garbage.server.sent().await), 0);
    assert!(next.is_some_and(|at| at <= chrono::Utc::now() + chrono::Duration::seconds(10)));
    // the first sync; the start's reading back still under way
    garbage.server.join(&garbage.state.bot, room(HOUSE)).await;
    mxbot_common::schedule::Rounds::round(&mut scheduler, chrono::Utc::now()).await;
    assert_eq!(follow_ups(garbage.server.sent().await), 0);
    tokio::time::timeout(Duration::from_secs(5), garbage.inbound.wait_caught_up())
        .await
        .expect("caught up");
    assert_eq!(garbage.confirmed().await, [ALICE]);
    mxbot_common::schedule::Rounds::round(&mut scheduler, chrono::Utc::now()).await;
    assert_eq!(follow_ups(garbage.server.sent().await), 0);
    let posted = garbage.state.persisted.read(|p| p.posted.clone()).unwrap();
    assert!(!posted.followup_sent);
}
