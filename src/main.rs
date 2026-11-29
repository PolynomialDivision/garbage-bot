mod commands;
mod config;
mod confirm;
#[cfg(test)]
mod inbound_tests;
mod message;
mod schedule;
mod sources;
mod state;
#[cfg(test)]
mod tests;

use commands::*;
use config::*;
use confirm::*;
use message::*;
use schedule::*;
use sources::*;
use state::*;

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{anyhow, Result};
use chrono::{DateTime, Datelike, LocalResult, NaiveDate, NaiveTime, TimeZone};
use chrono_tz::Tz;
use futures_util::FutureExt;
use mxbot_common::{
    admin::Dispatch,
    command::{Commands, Parsed, Spec},
    config::{MatrixConfig, SecurityConfig, TimeOfDay},
    format::{html_escape as escape_html, Message, Notify},
    matrix_sdk::{
        self,
        deserialized_responses::EncryptionInfo,
        ruma::{
            events::{
                reaction::OriginalSyncReactionEvent,
                room::message::{MessageType, OriginalSyncRoomMessageEvent},
                room::redaction::OriginalSyncRoomRedactionEvent,
            },
            EventId, OwnedEventId, OwnedTransactionId, OwnedUserId, TransactionId,
        },
        Room, RoomState,
    },
    reaction, reply,
    send::{self, SendKey},
    settings::Settings,
    supervise::{supervise_ticking, Alive},
    Bot,
};
use serde::{Deserialize, Serialize};
use tokio::{fs, sync::Mutex, time::sleep};
use tracing::{error, info, warn};
use url::Url;

/// The timezone without `[reminder] timezone` and `TZ`: the BSR's collection
/// dates are Berlin's.
const DEFAULT_REMINDER_TZ: Tz = chrono_tz::Europe::Berlin;

/// The timezone of collection dates and reminder wall-clock times, set once
/// at startup (see [`reminder_timezone`]). Never `chrono::Local`: containers
/// frequently retain an UTC `/etc/localtime` even when `TZ` is set.
static REMINDER_TZ: std::sync::OnceLock<Tz> = std::sync::OnceLock::new();

fn reminder_tz() -> Tz {
    REMINDER_TZ.get().copied().unwrap_or(DEFAULT_REMINDER_TZ)
}

/// `[reminder] timezone`, else the `TZ` environment variable (an IANA name,
/// as compose sets it), else Europe/Berlin. A name that is not a known zone
/// is an error, never a silent fallback.
fn reminder_timezone(configured: Option<Tz>, tz_env: Option<&str>) -> Result<Tz> {
    if let Some(tz) = configured {
        return Ok(tz);
    }
    match tz_env.map(|v| v.trim().trim_start_matches(':')) {
        None | Some("") => Ok(DEFAULT_REMINDER_TZ),
        Some(name) => name.parse().map_err(|_| {
            anyhow!("TZ={name:?} is not an IANA timezone; set [reminder] timezone instead")
        }),
    }
}

fn reminder_now() -> DateTime<Tz> {
    chrono::Utc::now().with_timezone(&reminder_tz())
}

fn reminder_now_utc() -> DateTime<chrono::Utc> {
    reminder_now().to_utc()
}

/// Matrix handlers run independently from the sync loop. Release builds abort
/// on a panic (Cargo.toml): the bot ends and Docker restarts it. Where panics
/// unwind (tests, debug builds), one is logged here instead of disappearing.
fn spawn_logged<F>(name: &'static str, future: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        if std::panic::AssertUnwindSafe(future)
            .catch_unwind()
            .await
            .is_err()
        {
            error!(task = name, "Background task panicked");
        }
    });
}

// ── main ──────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<()> {
    mxbot_common::logging::init("garbage_bot");

    let test_mode = std::env::args().any(|a| a == "--test");
    let mut config: Config =
        mxbot_common::config::load_toml(&mxbot_common::config::config_path_from_args())?;

    // Either a fixed schedule_id, or the address to look it up for. The
    // lookup itself waits until the state is loaded: a remembered ID makes it
    // unnecessary, and a BSR outage must not keep the bot from starting.
    let configured_schedule_id = config.bsr.schedule_id.take();
    let bsr_address = match configured_schedule_id {
        Some(_) => None,
        None => {
            let missing = || anyhow!("Config: set [bsr] schedule_id OR street + number");
            Some(BsrAddress {
                street: config.bsr.street.take().ok_or_else(missing)?,
                number: config.bsr.number.take().ok_or_else(missing)?,
                plz: config.bsr.plz.take(),
            })
        }
    };

    let tz = reminder_timezone(
        config.reminder.timezone,
        std::env::var("TZ").ok().as_deref(),
    )?;
    REMINDER_TZ
        .set(tz)
        .expect("the reminder timezone is set once");
    info!("Reminder timezone: {tz}");

    let store_path = mxbot_common::config::store_path_from_env();
    let settings = Settings::load(
        store_path.join("settings.json"),
        ReminderSettings {
            reminder_time: config.reminder.reminder_time,
            max_lateness_minutes: config.reminder.max_lateness_minutes,
            followup_minutes: config.reminder.followup_minutes,
        },
    )
    .await?;

    let bot = Bot::builder("garbage-bot", env!("CARGO_PKG_VERSION"))
        .store_path(&store_path)
        .settings(settings.store().clone())
        .admin_help(format!(
            "!garbage status · !garbage refresh\n\
             Settings: reminder_time (HH:MM, {tz}), max_lateness_minutes,\n\
             followup_minutes (nudge when nobody confirmed; 0 = off)"
        ))
        .start(&config.matrix, &config.security)
        .await?;

    let berlin_recycling_creds = config.berlin_recycling.map(|br| (br.username, br.password));
    if berlin_recycling_creds.is_some() {
        info!("Berlin Recycling credentials configured, paper pickups enabled");
    }

    let reminder_state_path = store_path.join("reminder_state.json");
    let persisted = load_persisted_state(&reminder_state_path).await;
    if let Some(ref pending) = persisted.pending_reminder {
        info!(
            "Restart recovery: found pending reminder for {} (attempt {}, {} room(s) already confirmed): will resume delivery",
            pending.date,
            pending.attempt,
            pending.sent_room_ids.len()
        );
    }

    let schedule_id = configured_schedule_id.or_else(|| {
        let address = bsr_address.as_ref()?;
        let id = persisted.remembered_schedule_id(address)?;
        info!("Using the remembered BSR schedule_id: {id}");
        Some(id)
    });

    let state = BotState {
        bot: bot.clone(),
        bsr_schedule_id: Arc::new(Mutex::new(schedule_id)),
        bsr_address,
        berlin_recycling_creds,
        waste_labels: config.waste_labels,
        waste_colors: config.waste_colors,
        settings,
        http: http_client(),
        reminder_state_path,
        edit_lock: Arc::new(Mutex::new(())),
        persisted: Arc::new(Mutex::new(persisted)),
        bsr_health: Arc::new(Mutex::new(SourceHealth::default())),
        br_health: Arc::new(Mutex::new(SourceHealth::default())),
    };

    // Look the schedule ID up now, so the log shows it early. If the BSR is
    // down, start anyway: reminders use the cached schedule and Berlin
    // Recycling, and the next refresh tries the lookup again.
    if let Err(e) = bsr_schedule_id(&state).await {
        warn!("{e:#}. Starting anyway, the next refresh tries again");
        let mut health = state.bsr_health.lock().await;
        health.last_error = Some(format!("{e:#}"));
        health.consecutive_failures += 1;
    }

    install_handlers(&state);

    // Scheduler. Supervised: if it ends, the bot exits and Docker restarts
    // it; a round that hangs makes the container unhealthy. Pauses are at
    // most 15 minutes, so an hour is three of them plus their rounds.
    if test_mode {
        spawn_logged("test-reminder", {
            let state = state.clone();
            async move {
                info!("Test mode: sending next upcoming reminder immediately");
                send_test_reminder(&state).await;
                info!("Test reminder sent. Waiting for reactions (Ctrl+C to quit)...");
            }
        });
    } else {
        supervise_ticking(
            "reminder scheduler",
            Duration::from_secs(60 * 60),
            |alive| run_scheduler(state.clone(), alive),
        );
    }

    info!("Starting Matrix sync...");
    bot.initial_sync().await;
    bot.run().await
}

/// What the bot receives: the admin console, `!garbage` commands, ✅ on the reminder and
/// their retraction.
fn install_handlers(state: &BotState) {
    let bot = state.bot.clone();
    // In-room messages: admin console first, then !garbage commands.
    bot.client.add_event_handler({
        let state = state.clone();
        move |ev: OriginalSyncRoomMessageEvent, room: Room, encryption: Option<EncryptionInfo>| {
            let state = state.clone();
            async move {
                if ev.sender == state.bot.user_id || room.state() != RoomState::Joined {
                    return;
                }
                if state
                    .bot
                    .admin
                    .handle(&room, &ev, encryption.as_ref())
                    .await
                    == Dispatch::Handled
                {
                    return;
                }

                let MessageType::Text(ref text) = ev.content.msgtype else {
                    return;
                };
                if let Some(cmd) = parse_garbage_command(text.body.trim()) {
                    spawn_logged(
                        "garbage-command",
                        handle_garbage_command(state.clone(), room, cmd, ev.sender.clone()),
                    );
                }
            }
        }
    });

    // Reactions
    bot.client.add_event_handler({
        let state = state.clone();
        move |ev: OriginalSyncReactionEvent, room: Room| {
            let state = state.clone();
            async move {
                if room.state() != RoomState::Joined {
                    return;
                }
                spawn_logged("reaction-handler", handle_reaction(state, room, ev));
            }
        }
    });

    // Retracted reactions
    bot.client.add_event_handler({
        let state = state.clone();
        move |ev: OriginalSyncRoomRedactionEvent, room: Room| {
            let state = state.clone();
            async move {
                if room.state() != RoomState::Joined || ev.sender == state.bot.user_id {
                    return;
                }
                spawn_logged("redaction-handler", handle_redaction(state, ev));
            }
        }
    });
}
