//! ✅ confirmations, retractions and the follow-up when nobody confirmed.

use super::*;

// ── Reaction handler ──────────────────────────────────────────────────────────

pub(crate) async fn handle_reaction(state: BotState, event: Event, reaction: Reaction) {
    if !is_done_reaction(&reaction.key) {
        return;
    }
    let related_id = reaction.target.to_string();
    let is_reminder = {
        let persisted = state.persisted.lock().await;
        persisted
            .posted
            .as_ref()
            .is_some_and(|posted| posted.is_reminder_event(&related_id))
    };
    if !is_reminder {
        return; // not the current reminder
    }

    let name = event
        .sender_name()
        .await
        .unwrap_or_else(|| event.sender.localpart().to_owned());

    let posted = {
        let mut persisted = state.persisted.lock().await;
        let Some(posted) = persisted
            .posted
            .as_mut()
            .filter(|posted| posted.is_reminder_event(&related_id))
        else {
            return;
        };
        let reaction_id = event.event_id.to_string();
        if !add_confirmation(
            posted,
            event.sender.as_str(),
            &name,
            reminder_now_utc(),
            &reaction_id,
        ) {
            // Already confirmed; the extra reaction is remembered for retraction.
            save_persisted_state(&state.reminder_state_path, &persisted).await;
            return;
        }
        let posted = posted.clone();
        save_persisted_state(&state.reminder_state_path, &persisted).await;
        posted
    };
    info!(
        "Confirmation from {name} for {} ({} total)",
        posted.date,
        posted.confirmations.len()
    );
    edit_reminder_messages(&state).await;
}

/// Record a ✅ from `user_id`; true if this made them a new confirmer
/// (a second ✅-type reaction from them is only remembered for retraction).
pub(crate) fn add_confirmation(
    posted: &mut PostedReminder,
    user_id: &str,
    name: &str,
    at: DateTime<chrono::Utc>,
    reaction_id: &str,
) -> bool {
    if let Some(existing) = posted
        .confirmations
        .iter_mut()
        .find(|c| c.user_id == user_id)
    {
        existing.reaction_ids.push(reaction_id.to_owned());
        return false;
    }
    posted.confirmations.push(Confirmation {
        user_id: user_id.to_owned(),
        name: name.to_owned(),
        at,
        reaction_ids: vec![reaction_id.to_owned()],
    });
    true
}

/// Forget a retracted reaction; true if its user thereby no longer confirms.
pub(crate) fn remove_confirmation_reaction(posted: &mut PostedReminder, reaction_id: &str) -> bool {
    let Some(index) = posted
        .confirmations
        .iter()
        .position(|c| c.reaction_ids.iter().any(|id| id == reaction_id))
    else {
        return false;
    };
    let confirmation = &mut posted.confirmations[index];
    confirmation.reaction_ids.retain(|id| id != reaction_id);
    if confirmation.reaction_ids.is_empty() {
        posted.confirmations.remove(index);
        return true;
    }
    false
}

/// A retracted ✅ on the current reminder takes the confirmation back.
pub(crate) async fn handle_redaction(state: BotState, event: Event, redaction: Redaction) {
    let Some(redacted) = redaction.target else {
        return;
    };
    let withdrawn = {
        let mut persisted = state.persisted.lock().await;
        let Some(posted) = persisted.posted.as_mut() else {
            return;
        };
        if !remove_confirmation_reaction(posted, redacted.as_str()) {
            save_persisted_state(&state.reminder_state_path, &persisted).await;
            return;
        }
        let date = posted.date;
        save_persisted_state(&state.reminder_state_path, &persisted).await;
        date
    };
    info!(
        "{} withdrew their confirmation for {withdrawn}",
        event.sender
    );
    edit_reminder_messages(&state).await;
}

/// Rewrite the reminder in every room to show who confirmed, and the follow-up so it no
/// longer says nobody did. An edit instead of a new message: the room sees the reminder turn
/// into "✅ Done by Alice" without another notification. The live messages render from the
/// latest state when the edit goes out, one after the other, and not at all when the text is
/// what they show already.
pub(crate) async fn edit_reminder_messages(state: &BotState) {
    let Some(date) = state.persisted.lock().await.posted.as_ref().map(|p| p.date) else {
        return;
    };
    for id in [Kind::Reminder.id(date), Kind::Followup.id(date)] {
        if let Err(e) = state.live.update_everywhere(&id).await {
            error!("Failed to update the reminder messages: {e:#}");
        }
    }
}

/// A live message of the bot: the reminder of a date, or its follow-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Reminder,
    Followup,
}

impl Kind {
    /// The name of this message for `date`: `reminder:2026-12-01`, `followup:2026-12-01`.
    pub(crate) fn id(self, date: NaiveDate) -> String {
        match self {
            Kind::Reminder => format!("reminder:{date}"),
            Kind::Followup => format!("followup:{date}"),
        }
    }

    fn parse(id: &str) -> Option<(Kind, NaiveDate)> {
        let (kind, date) = id.split_once(':')?;
        let kind = match kind {
            "reminder" => Kind::Reminder,
            "followup" => Kind::Followup,
            _ => return None,
        };
        Some((kind, date.parse().ok()?))
    }
}

/// The reminder and its follow-up as live messages, from the reminder state (where they are:
/// `posted.event_ids`, `posted.followup_event_ids`).
pub(crate) struct Reminders {
    pub(crate) persisted: Arc<Mutex<PersistedState>>,
    pub(crate) waste_colors: HashMap<String, String>,
    pub(crate) path: PathBuf,
}

impl live::Source for Reminders {
    async fn shown(&self) -> Vec<live::Shown> {
        let persisted = self.persisted.lock().await;
        let Some(posted) = persisted.posted.as_ref() else {
            return Vec::new();
        };
        let mut shown = Vec::new();
        for (kind, events) in [
            (Kind::Reminder, &posted.event_ids),
            (Kind::Followup, &posted.followup_event_ids),
        ] {
            for (room, event) in events {
                let (Ok(room), Ok(event)) = (
                    OwnedRoomId::try_from(room.as_str()),
                    OwnedEventId::try_from(event.as_str()),
                ) else {
                    continue;
                };
                let one = live::Shown::new(kind.id(posted.date), &room, &event);
                // ✅ counts on the reminder only
                shown.push(match kind {
                    Kind::Reminder => one.taps(),
                    Kind::Followup => one,
                });
            }
        }
        shown
    }

    async fn render(&self, id: &str, room: &RoomId, purpose: live::Purpose) -> Option<live::View> {
        let (kind, date) = Kind::parse(id)?;
        let posted = self.persisted.lock().await.posted.clone()?;
        if posted.date != date {
            // an older reminder: the current one replaced it
            return None;
        }
        // the original mentioned @room: an edit does not notify everyone again
        let quiet = Notify::OnlyNew {
            before: Default::default(),
            room: true,
        };
        let view = match kind {
            Kind::Reminder => {
                let confirmed_by = posted.confirmed_by();
                let (plain, html) = build_reminder(
                    &posted.pickups,
                    posted.date,
                    &self.waste_colors,
                    confirmed_by.as_deref(),
                );
                live::View::new(reminder_message(&plain, &html)).buttons(&["✅"])
            }
            Kind::Followup => {
                let at = posted.followup_at.unwrap_or_else(reminder_now_utc);
                let (plain, html) = followup_text(&posted, at.with_timezone(&reminder_tz()));
                let message = match purpose {
                    live::Purpose::Edit => Message::html(plain, html).mention_room(),
                    live::Purpose::Post => {
                        let reminder = posted.event_ids.get(room.as_str())?;
                        followup_message(
                            &plain,
                            &html,
                            &OwnedEventId::try_from(reminder.as_str()).ok()?,
                        )
                    }
                };
                live::View::new(message)
            }
        };
        Some(view.notify(quiet))
    }

    async fn posted(&self, id: &str, room: &RoomId, event: &EventId) {
        let Some((kind, date)) = Kind::parse(id) else {
            return;
        };
        let mut persisted = self.persisted.lock().await;
        let Some(posted) = persisted.posted.as_mut().filter(|p| p.date == date) else {
            return;
        };
        let events = match kind {
            Kind::Reminder => &mut posted.event_ids,
            Kind::Followup => &mut posted.followup_event_ids,
        };
        events.insert(room.to_string(), event.to_string());
        save_persisted_state(&self.path, &persisted).await;
    }
}

// ── Follow-up when nobody confirmed ──────────────────────────────────────────

/// Collection crews start early; a nudge after this hour on collection day
/// would only arrive once the bins are gone.
pub(crate) const LAST_FOLLOWUP_HOUR: u32 = 6;

/// When the one follow-up for `posted` is due, if it still can be: not yet
/// sent, nobody confirmed, and before the early morning of collection day.
pub(crate) fn followup_due_at(
    posted: &PostedReminder,
    followup_after: chrono::Duration,
) -> Option<DateTime<chrono::Utc>> {
    if posted.followup_sent || !posted.confirmations.is_empty() {
        return None;
    }
    let due = posted.sent_at + followup_after;
    let deadline = resolve_local(
        &reminder_tz(),
        posted
            .date
            .and_hms_opt(LAST_FOLLOWUP_HOUR, 0, 0)
            .expect("valid time"),
    );
    (due < deadline.to_utc()).then_some(due)
}

/// The follow-up as posted at `now`, or (once someone confirmed) turned
/// into a short all-clear so it no longer claims nobody did.
pub(crate) fn followup_text(posted: &PostedReminder, now: DateTime<Tz>) -> (String, String) {
    if let Some(names) = posted.confirmed_by() {
        let plain = format!("✅ Bins are out. Thanks, {names}! 🙌");
        let html = format!("✅ Bins are out. Thanks, {}! 🙌", escape_html(&names));
        return (plain, html);
    }
    let when = if now.date_naive() >= posted.date {
        "this morning"
    } else {
        "tomorrow morning"
    };
    let plain = format!(
        "⏰ @room Nobody has confirmed the bins yet.\n\
         🚛 Pickup is {when}.\n\
         👉 Tap ✅ on the reminder once they're out."
    );
    let html = plain.replace('\n', "<br>");
    (plain, html)
}

/// Post the follow-up once, as a reply to the reminder in each room.
pub(crate) async fn maybe_send_followup(state: &BotState) {
    let Some(followup_after) = state.followup_after() else {
        return;
    };
    let now = reminder_now();
    let posted = {
        let mut persisted = state.persisted.lock().await;
        let Some(posted) = persisted.posted.as_mut() else {
            return;
        };
        match followup_due_at(posted, followup_after) {
            Some(due) if now.to_utc() >= due => {}
            Some(_) => return,
            None => {
                return;
            }
        }
        // Marked before sending: one follow-up at most, even if a send fails.
        posted.followup_sent = true;
        posted.followup_at = Some(now.to_utc());
        let posted = posted.clone();
        save_persisted_state(&state.reminder_state_path, &persisted).await;
        posted
    };

    let (plain, html) = followup_text(&posted, now);
    for room in state.bot.broadcast_rooms() {
        let Some(event_id) = posted
            .event_ids
            .get(room.room_id().as_str())
            .and_then(|id| id.parse::<OwnedEventId>().ok())
        else {
            continue;
        };
        let message = followup_message(&plain, &html, &event_id);
        let key = SendKey::stored(format!(
            "garbage-followup-{}-{}",
            posted.date,
            room.room_id()
        ));
        match send::post(&room, &message, &key).await {
            Ok(followup_id) => {
                info!("Follow-up sent to {} for {}", room.room_id(), posted.date);
                let mut persisted = state.persisted.lock().await;
                if let Some(current) = persisted.posted.as_mut().filter(|p| p.date == posted.date) {
                    current
                        .followup_event_ids
                        .insert(room.room_id().to_string(), followup_id.to_string());
                    save_persisted_state(&state.reminder_state_path, &persisted).await;
                }
            }
            Err(e) => error!("Failed to send follow-up to {}: {e}", room.room_id()),
        }
    }
}
