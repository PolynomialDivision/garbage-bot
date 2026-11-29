//! What reaches the bot and what it answers, against the mock homeserver.

use super::*;
use mxbot_common::{
    matrix_sdk::ruma::{
        event_id, events::room::message::RoomMessageEventContentWithoutRelation,
        events::AnySyncTimelineEvent, serde::Raw, MilliSecondsSinceUnixEpoch, RoomId, UserId,
    },
    testing::{deliver, events, security, Homeserver},
};

const HOUSE: &str = "!house:example.org";
const ELSEWHERE: &str = "!elsewhere:example.org";
const ADMIN_DM: &str = "!admin-dm:example.org";
const ADMIN: &str = "@admin:example.org";
const ALICE: &str = "@alice:example.org";

struct Garbage {
    server: Homeserver,
    state: BotState,
    inbound: mxbot_common::dispatch::Inbound,
    store: PathBuf,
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
    let server = Homeserver::new().await;
    let store = std::env::temp_dir().join(format!("garbage-inbound-{}", TransactionId::new()));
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
    let state = BotState {
        bot,
        bsr_schedule_id: Arc::new(Mutex::new(None)),
        bsr_address: None,
        berlin_recycling_creds: None,
        waste_labels: HashMap::new(),
        waste_colors: HashMap::new(),
        settings,
        http: http_client(),
        reminder_state_path: store.join("reminder_state.json"),
        edit_lock: Arc::new(Mutex::new(())),
        persisted: Arc::new(Mutex::new(persisted)),
        bsr_health: Arc::new(Mutex::new(SourceHealth::default())),
        br_health: Arc::new(Mutex::new(SourceHealth::default())),
    };
    let inbound = inbound(&state).start().await.unwrap();
    Garbage {
        server,
        state,
        inbound,
        store,
    }
}

impl Garbage {
    /// `events` in `room`, one sync, handled.
    async fn deliver(&self, room_id: &str, events: Vec<Raw<AnySyncTimelineEvent>>) {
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

    async fn confirmations(&self) -> usize {
        let persisted = self.state.persisted.lock().await;
        persisted.posted.as_ref().unwrap().confirmations.len()
    }
}

fn from(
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
