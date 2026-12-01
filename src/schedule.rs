//! The reminder on `mxbot_common::schedule`: a daily job at `reminder_time` (a setting) that
//! decides the next day's reminder and keeps it as pending in `reminder_state.json` before
//! anything is sent, until that day ends; the pending reminder taken into every room (the rooms
//! that have it are never sent to again, also after a restart), retried with backoff until it
//! is everywhere or too late; and the follow-up when nobody confirmed, as a one-time slot.

use super::*;
use mxbot_common::schedule::{
    self, Book, Deliver, Deliveries, Delivery, Job, Ledger, Once, Outcome, Pending, Rounds, Rule,
    Runner, Settled, Slot,
};

/// A round every 15 minutes at least: an empty day is looked at again that often.
const ROUND: Duration = Duration::from_secs(15 * 60);

/// What a reminder takes into the rooms: the collection date and its pickups.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Reminder {
    pub(crate) date: NaiveDate,
    pub(crate) pickups: Vec<Pickup>,
}

/// A reminder decided (pickups and date) and kept before any send, with the rooms that have
/// it: `pending_reminder` in the state file, its fields as before.
pub(crate) type PendingReminder = Pending<Reminder>;

/// The reminder's rule: every day at `time`, in [`zone`].
pub(crate) fn reminder_rule(time: TimeOfDay) -> Rule {
    Rule::daily(time)
}

/// Whether a pending reminder is past being useful at `now`: the collection day has begun, or
/// it is `max_lateness` old. Its "put them out tonight" would be wrong by then.
pub(crate) fn is_pending_expired(
    pending: &PendingReminder,
    now: DateTime<Tz>,
    max_lateness: chrono::Duration,
) -> bool {
    let collection_day = zone().at(pending.date.and_time(NaiveTime::MIN));
    pending.expired(now.to_utc(), max_lateness, collection_day)
}

pub(crate) fn reminder_transaction_id(
    pending: &PendingReminder,
    room_id: &str,
) -> OwnedTransactionId {
    let mut labels: Vec<&str> = pending.pickups.iter().map(|p| p.label.as_str()).collect();
    labels.sort_unstable();
    format!(
        "garbage-reminder-{}-{}-{}",
        pending.date,
        room_id,
        labels.join("-")
    )
    .into()
}

/// Send `plain`/`html` to one room, track it for ✅ confirmations, and seed a
/// ✅ reaction so users have an immediate button to tap. Shared by the
/// persisted/retried production path and the ephemeral `--test` path so
/// there's exactly one place that knows how to deliver a reminder message.
pub(crate) async fn deliver_reminder_to_room(
    room: &Room,
    plain: &str,
    html: &str,
    transaction_id: Option<OwnedTransactionId>,
) -> matrix_sdk::Result<OwnedEventId> {
    // A fixed transaction ID (the persisted reminder's) makes a retry after a
    // restart return the posted event instead of a second reminder, and its
    // seed reaction likewise.
    let transaction_id = transaction_id.unwrap_or_else(TransactionId::new);
    let message = reminder_message(plain, html);
    let event_id = send::post(room, &message, &SendKey::stored(transaction_id.clone())).await?;

    let seed = SendKey::stored(format!("{transaction_id}-seed"));
    if let Err(e) = reaction::react(room, &event_id, "✅", &seed).await {
        warn!(room_id = %room.room_id(), %event_id, "Could not add the ✅ button: {e}");
    }
    Ok(event_id)
}

/// Remember where the reminder for `date` was posted, so ✅ reactions on it
/// can be matched (also after a restart) and the message edited.
pub(crate) fn record_posted(
    persisted: &mut PersistedState,
    pickups: &[Pickup],
    date: NaiveDate,
    delivered: Vec<(String, String)>,
) {
    record_posted_at(persisted, pickups, date, delivered, reminder_now_utc());
}

/// [`record_posted`] with the time it was sent.
pub(crate) fn record_posted_at(
    persisted: &mut PersistedState,
    pickups: &[Pickup],
    date: NaiveDate,
    delivered: Vec<(String, String)>,
    sent_at: DateTime<chrono::Utc>,
) {
    if delivered.is_empty() {
        return;
    }
    let posted = match &mut persisted.posted {
        Some(posted) if posted.date == date => posted,
        slot => slot.insert(PostedReminder {
            date,
            pickups: pickups.to_vec(),
            event_ids: HashMap::new(),
            sent_at,
            confirmations: Vec::new(),
            followup_sent: false,
            followup_at: None,
            followup_event_ids: HashMap::new(),
        }),
    };
    posted.event_ids.extend(delivered);
}

// ── The scheduler ───────────────────────────────────────────────────────────

/// The reminder's job, its delivery and the follow-up, one round at a time.
pub(crate) struct Scheduler {
    state: BotState,
    reminder: Runner,
    deliveries: Deliveries,
    followup: Once,
}

impl Scheduler {
    #[cfg(test)]
    pub(crate) fn new(state: BotState) -> Self {
        Self::build(state, None)
    }

    /// [`Scheduler::new`] reporting to `alive`, as [`run_scheduler`] does.
    #[cfg(test)]
    pub(crate) fn reporting(state: BotState, alive: &Alive) -> Self {
        Self::build(state, Some(alive))
    }

    fn build(state: BotState, alive: Option<&Alive>) -> Self {
        let settings = state.settings.clone();
        // From the reminder time until that day ends, as before: a restart late in the
        // evening still sends it, one after midnight does not (it would say "tomorrow").
        let job = Job::new(
            "reminder",
            zone(),
            Delivery::AtLeastOnce,
            Duration::ZERO,
            move || Some(reminder_rule(settings.get().reminder_time)),
        )
        .until_day_end()
        .max_sleep(ROUND);
        let mut reminder = Runner::new(job);
        let mut deliveries = Deliveries::new("reminder");
        if let Some(alive) = alive {
            reminder = reminder.report_to(alive.clone());
            deliveries = deliveries.report_to(alive.clone());
        }
        Self {
            state,
            reminder,
            deliveries,
            // However late, but not from 06:00 on the collection day on (`FollowUp::until`).
            followup: Once::new("follow-up", Duration::MAX),
        }
    }
}

impl Rounds for Scheduler {
    async fn round(&mut self, now: DateTime<chrono::Utc>) -> Option<DateTime<chrono::Utc>> {
        let state = &self.state;
        // First decide (and keep) the reminder, then deliver it in the same round.
        let mut decide = |slot: Slot| decide_reminder(state, slot, now);
        let decided = self.reminder.round(&Sent(state), now, &mut decide).await;
        let delivering = self.deliveries.round(&Delivering(state), now).await;
        let followup = if caught_up(state) {
            let mut follow_up = |_: (NaiveDate, DateTime<chrono::Utc>)| send_followup(state, now);
            self.followup
                .round(&FollowUp(state), now, &mut follow_up)
                .await
        } else {
            // A tick given while the bot was away may not be in yet: no "nobody has confirmed"
            // before it is. A follow-up that is due waits and is looked at again shortly.
            followup_waits(state, now)
                .await
                .then(|| now + chrono::Duration::from_std(CATCH_UP_LOOK).expect("short"))
        };
        schedule::earliest([decided, delivering, followup])
    }
}

/// The reminder's slot on its day: the next day's pickups, kept as pending before any send.
async fn decide_reminder(state: &BotState, slot: Slot, now: DateTime<chrono::Utc>) -> Outcome {
    let target_date = slot.local.date() + chrono::Duration::days(1);
    if let Some(pending) = &state.persisted.read(|p| p.pending_reminder.clone()) {
        // an older one still on its way (it expires at the latest when its day begins)
        info!(
            "Reminder for {target_date} waits for the one for {}",
            pending.date
        );
        return Outcome::NothingYet(ROUND);
    }
    let pickups = fetch_all_pickups(state).await;
    let day_pickups = pickups_for_date(&pickups, target_date);

    state
        .persisted
        .change(|persisted| {
            persisted.last_checked_date = Some(target_date);
            if day_pickups.is_empty() {
                // A schedule that is behind must not keep a later pickup from its reminder:
                // looked at again until the day ends.
                info!("No pickups on {target_date}, skipping reminder.");
                Outcome::NothingYet(ROUND)
            } else {
                info!(
                    "Reminder due for {target_date}: {} pickup(s)",
                    day_pickups.len()
                );
                persisted.pending_reminder = Some(Pending::new(
                    Reminder {
                        date: target_date,
                        pickups: day_pickups,
                    },
                    now,
                ));
                Outcome::Done
            }
        })
        .await
        .unwrap_or_else(NotSaved::logged)
}

/// The reminder's ledger: a slot (the evening before a collection day) is handled when that
/// day's reminder is pending, sent everywhere, or given up as too late.
struct Sent<'a>(&'a BotState);

impl Ledger for Sent<'_> {
    async fn is_done(&self, _entry: &str, slot: &Slot) -> anyhow::Result<bool> {
        let target = Some(slot.local.date() + chrono::Duration::days(1));
        Ok(self.0.persisted.read(|persisted| {
            persisted.last_sent_date == target
                || persisted.last_expired_date == target
                || persisted.pending_reminder.as_ref().map(|p| p.date) == target
        }))
    }

    async fn mark_done(&self, _entry: &str, _slot: &Slot) -> anyhow::Result<()> {
        // the pending reminder in the state file is the record
        Ok(())
    }
}

/// The pending reminder as the schedule delivers it.
struct Delivering<'a>(&'a BotState);

impl Deliver for Delivering<'_> {
    type Item = Reminder;

    async fn pending(&self) -> Option<PendingReminder> {
        self.0.persisted.read(|p| p.pending_reminder.clone())
    }

    fn rooms(&self) -> Vec<OwnedRoomId> {
        self.0
            .bot
            .broadcast_rooms()
            .iter()
            .map(|room| room.room_id().to_owned())
            .collect()
    }

    fn expired(&self, pending: &PendingReminder, now: DateTime<chrono::Utc>) -> bool {
        is_pending_expired(
            pending,
            now.with_timezone(&reminder_tz()),
            self.0.max_lateness(),
        )
    }

    async fn send(
        &self,
        pending: &PendingReminder,
        room_id: &RoomId,
        now: DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        let room = self
            .0
            .bot
            .client
            .get_room(room_id)
            .ok_or_else(|| anyhow!("not in the room"))?;
        let (plain, html) =
            build_reminder(&pending.pickups, pending.date, &self.0.waste_colors, None);
        let transaction_id = reminder_transaction_id(pending, room_id.as_str());
        let event_id = deliver_reminder_to_room(&room, &plain, &html, Some(transaction_id)).await?;
        info!(
            "Reminder delivered: room={room_id} date={} event_id={event_id}",
            pending.date
        );
        // Recorded right away so an immediate ✅ is already matched.
        self.0
            .persisted
            .change(|persisted| {
                record_posted_at(
                    persisted,
                    &pending.pickups,
                    pending.date,
                    vec![(room_id.to_string(), event_id.to_string())],
                    now,
                )
            })
            .await
            .unwrap_or_else(NotSaved::logged);
        Ok(())
    }

    async fn settle(&self, pending: PendingReminder, settled: Settled) {
        self.0
            .persisted
            .change(|persisted| match settled {
                Settled::Waiting => persisted.pending_reminder = Some(pending),
                Settled::Delivered => {
                    persisted.last_sent_date = Some(pending.date);
                    persisted.pending_reminder = None;
                }
                Settled::Expired => {
                    persisted.pending_reminder = None;
                    persisted.last_expired_date = Some(pending.date);
                }
            })
            .await
            .unwrap_or_else(NotSaved::logged);
    }

    fn describe(&self, pending: &PendingReminder) -> String {
        format!("reminder for {}", pending.date)
    }
}

/// How soon a due follow-up looks again while the bot has not caught up yet.
const CATCH_UP_LOOK: Duration = Duration::from_secs(10);

/// Whether the bot has heard what happened while it was away (the pipeline caught up since its
/// start): until then a ✅ given meanwhile may not be counted yet.
fn caught_up(state: &BotState) -> bool {
    state
        .bot
        .started_inbound()
        .is_none_or(|inbound| inbound.caught_up())
}

/// Whether a follow-up is due by `now` (and waits for [`caught_up`]).
async fn followup_waits(state: &BotState, now: DateTime<chrono::Utc>) -> bool {
    let book = FollowUp(state);
    book.entries()
        .await
        .iter()
        .any(|entry| entry.1 <= now && now < followup_deadline(entry.0))
}

/// The follow-up as a one-time slot: due once while nobody confirmed (see
/// [`followup_due_at`]), marked as sent before it is sent.
struct FollowUp<'a>(&'a BotState);

impl Book for FollowUp<'_> {
    /// The reminder's date and when its follow-up is due.
    type Entry = (NaiveDate, DateTime<chrono::Utc>);

    async fn entries(&self) -> Vec<Self::Entry> {
        let Some(after) = self.0.followup_after() else {
            return Vec::new();
        };
        self.0.persisted.read(|persisted| {
            persisted
                .posted
                .as_ref()
                .and_then(|posted| Some((posted.date, followup_due_at(posted, after)?)))
                .into_iter()
                .collect()
        })
    }

    fn at(&self, entry: &Self::Entry) -> Option<DateTime<chrono::Utc>> {
        Some(entry.1)
    }

    /// From 06:00 on the collection day it is no use (the bins are out or it is too late),
    /// also when the bot was down at its time.
    fn until(&self, entry: &Self::Entry) -> Option<DateTime<chrono::Utc>> {
        Some(followup_deadline(entry.0))
    }

    async fn take(&self, entry: &Self::Entry, now: DateTime<chrono::Utc>) -> anyhow::Result<()> {
        self.0
            .persisted
            .change(|persisted| {
                let posted = persisted
                    .posted
                    .as_mut()
                    .filter(|p| p.date == entry.0 && !p.followup_sent && p.confirmations.is_empty())
                    .ok_or_else(|| anyhow!("the follow-up is no longer due"))?;
                // Marked before sending: one follow-up at most, even if a send fails.
                posted.followup_sent = true;
                posted.followup_at = Some(now);
                Ok(())
            })
            .await
            .unwrap_or_else(NotSaved::logged)
    }
}

/// The scheduler for the rest of the bot's life: a round at each slot, retry and follow-up,
/// at least every 15 minutes, and at once when a setting changes.
pub(crate) async fn run_scheduler(state: BotState, alive: Alive) {
    info!(
        timezone = %reminder_tz(),
        reminder_time = %state.settings.get().reminder_time,
        "Reminder scheduler started"
    );
    let changes = state.settings.store().subscribe();
    let scheduler = Scheduler::build(state, Some(&alive));
    schedule::drive(scheduler, Some(alive), ROUND, Some(changes)).await
}

/// One-shot `--test` path: send the next upcoming reminder immediately and
/// don't loop. Deliberately does not touch `state.persisted`'s pending/sent
/// tracking: it's a manual dev trigger, not part of the daily production
/// cadence, and shouldn't affect what the real scheduler considers "already
/// sent".
pub(crate) async fn send_test_reminder(state: &BotState) {
    let pickups = fetch_all_pickups(state).await;
    let today = reminder_now().date_naive();
    let Some(next_date) = pickups
        .iter()
        .filter(|p| p.date >= today)
        .map(|p| p.date)
        .min()
    else {
        warn!("No upcoming pickups found");
        return;
    };
    let day_pickups = pickups_for_date(&pickups, next_date);
    info!("Test mode: using pickup date {next_date}");

    // Wait up to 30s for the first sync to populate rooms.
    let mut tries = 0u32;
    let rooms = loop {
        let joined = state.bot.broadcast_rooms();
        if !joined.is_empty() {
            break joined;
        }
        if tries >= 60 {
            warn!("No joined rooms after 30s, bot not invited yet?");
            return;
        }
        sleep(Duration::from_millis(500)).await;
        tries += 1;
    };

    let (plain, html) = build_reminder(&day_pickups, next_date, &state.waste_colors, None);
    let mut delivered = Vec::new();
    for room in rooms {
        match deliver_reminder_to_room(&room, &plain, &html, None).await {
            Ok(event_id) => {
                info!(
                    "Sent test reminder to {}, event_id={}",
                    room.room_id(),
                    event_id
                );
                delivered.push((room.room_id().to_string(), event_id.to_string()));
            }
            Err(e) => error!("Failed to send test reminder to {}: {e}", room.room_id()),
        }
    }
    // Tracked like a real reminder so ✅ on the test message can be tried
    // out; the next real reminder replaces it.
    state
        .persisted
        .change(|persisted| record_posted(persisted, &day_pickups, next_date, delivered))
        .await
        .unwrap_or_else(NotSaved::logged);
}
