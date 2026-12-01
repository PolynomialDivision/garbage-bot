//! Persisted reminder state and the shared runtime state.

use super::*;

// ── Persistent state ─────────────────────────────────────────────────────────
//
// Survives container restarts via `store/reminder_state.json` (a `persist::JsonFile`: each
// change saved under its lock, written atomically). A file that does not parse is moved
// aside and the bot starts empty.

/// The most recent reminder that reached at least one room: where it was
/// posted and who confirmed it. Persisted so ✅ taps keep working (and the
/// follow-up stays suppressed) across restarts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PostedReminder {
    pub(crate) date: NaiveDate,
    pub(crate) pickups: Vec<Pickup>,
    /// Room ID → event ID of the reminder message in that room.
    pub(crate) event_ids: HashMap<String, String>,
    pub(crate) sent_at: DateTime<chrono::Utc>,
    #[serde(default)]
    pub(crate) confirmations: Vec<Confirmation>,
    #[serde(default)]
    pub(crate) followup_sent: bool,
    /// When the follow-up went out, so its wording can be re-rendered.
    #[serde(default)]
    pub(crate) followup_at: Option<DateTime<chrono::Utc>>,
    /// Room ID → event ID of the follow-up in that room.
    #[serde(default)]
    pub(crate) followup_event_ids: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Confirmation {
    pub(crate) user_id: String,
    pub(crate) name: String,
    pub(crate) at: DateTime<chrono::Utc>,
    /// The ✅-type reactions this user put on the reminder. Retracting the
    /// last one withdraws the confirmation.
    #[serde(default)]
    pub(crate) reaction_ids: Vec<String>,
}

impl PostedReminder {
    pub(crate) fn is_reminder_event(&self, event_id: &str) -> bool {
        self.event_ids.values().any(|id| id == event_id)
    }

    /// "Alice (21:14), Bob (21:20)": who confirmed, in order.
    pub(crate) fn confirmed_by(&self) -> Option<String> {
        (!self.confirmations.is_empty()).then(|| {
            self.confirmations
                .iter()
                .map(|c| {
                    format!(
                        "{} ({})",
                        c.name,
                        c.at.with_timezone(&reminder_tz()).format("%H:%M")
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct PersistedState {
    #[serde(default)]
    pub(crate) bsr_cache: Vec<Pickup>,
    #[serde(default)]
    pub(crate) br_cache: Vec<Pickup>,
    /// The most recent date whose "tomorrow" reminder has already been
    /// evaluated (sent or found to have no pickups): prevents refetching
    /// and re-deciding every scheduler tick after the target time has passed
    /// for the day.
    #[serde(default)]
    pub(crate) last_checked_date: Option<NaiveDate>,
    /// The most recent date whose reminder was *fully* delivered. Distinct
    /// from `last_checked_date` so an empty day never looks like a sent one.
    #[serde(default)]
    pub(crate) last_sent_date: Option<NaiveDate>,
    /// The most recent date whose reminder was given up on unsent after
    /// exceeding `max_lateness`: surfaced in `!garbage status` so a silent
    /// (but deliberate) non-delivery is still visible.
    #[serde(default)]
    pub(crate) last_expired_date: Option<NaiveDate>,
    #[serde(default)]
    pub(crate) pending_reminder: Option<PendingReminder>,
    #[serde(default)]
    pub(crate) posted: Option<PostedReminder>,
    /// The BSR schedule ID looked up from the configured address, so a
    /// restart does not need the BSR street search again.
    #[serde(default)]
    pub(crate) bsr_lookup: Option<BsrLookup>,
}

/// The address from `[bsr]` that the schedule ID is looked up for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BsrAddress {
    pub(crate) street: String,
    pub(crate) number: String,
    #[serde(default)]
    pub(crate) plz: Option<String>,
}

/// A remembered lookup. Kept together with its address so a changed address
/// in the config is looked up afresh instead of reusing the old ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BsrLookup {
    pub(crate) address: BsrAddress,
    pub(crate) schedule_id: String,
}

impl PersistedState {
    /// The remembered schedule ID, if it was looked up for `address`.
    pub(crate) fn remembered_schedule_id(&self, address: &BsrAddress) -> Option<String> {
        self.bsr_lookup
            .as_ref()
            .filter(|lookup| lookup.address == *address)
            .map(|lookup| lookup.schedule_id.clone())
    }
}

/// Operational health of one schedule source, for `!garbage status`/`refresh`.
/// Intentionally not persisted. It's operational telemetry, not data that
/// needs to survive a restart (the pickup caches inside `PersistedState` are
/// what actually needs that guarantee).
#[derive(Debug, Clone, Default)]
pub(crate) struct SourceHealth {
    pub(crate) last_success: Option<DateTime<Tz>>,
    pub(crate) last_error: Option<String>,
    pub(crate) consecutive_failures: u32,
}

// ── Shared state ──────────────────────────────────────────────────────────────

#[derive(Clone)]
pub(crate) struct BotState {
    pub(crate) bot: Bot,
    /// The BSR schedule ID once known: configured, remembered or looked up.
    /// `None` until a lookup succeeds; every BSR refresh retries it.
    pub(crate) bsr_schedule_id: Arc<Mutex<Option<String>>>,
    /// The address to look the schedule ID up for. `None` when `[bsr]` sets
    /// `schedule_id` directly.
    pub(crate) bsr_address: Option<BsrAddress>,
    pub(crate) berlin_recycling_creds: Option<(String, String)>,
    pub(crate) waste_labels: HashMap<String, String>,
    pub(crate) waste_colors: HashMap<String, String>,
    /// Reminder time and lateness, adjustable with `!admin set`.
    pub(crate) settings: Settings<ReminderSettings>,
    pub(crate) http: reqwest::Client,
    /// The reminder and its follow-up, edited in place (in order, from the latest state).
    pub(crate) live: Live<Reminders>,
    /// `store/reminder_state.json`, on the same bind-mounted volume as the Matrix session
    /// store so it survives container restarts/recreation.
    pub(crate) persisted: JsonFile<PersistedState>,
    pub(crate) bsr_health: Arc<Mutex<SourceHealth>>,
    pub(crate) br_health: Arc<Mutex<SourceHealth>>,
}

/// Runtime settings; defaults come from `[reminder]` in the config file.
#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct ReminderSettings {
    pub(crate) reminder_time: TimeOfDay,
    pub(crate) max_lateness_minutes: u32,
    pub(crate) followup_minutes: u32,
}

impl BotState {
    pub(crate) fn max_lateness(&self) -> chrono::Duration {
        chrono::Duration::minutes(self.settings.get().max_lateness_minutes as i64)
    }

    pub(crate) fn followup_after(&self) -> Option<chrono::Duration> {
        let minutes = self.settings.get().followup_minutes;
        (minutes > 0).then(|| chrono::Duration::minutes(minutes as i64))
    }
}
