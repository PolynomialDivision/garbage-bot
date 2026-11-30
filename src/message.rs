//! Formatting of the reminder message.

use super::*;

// ── Message formatting ────────────────────────────────────────────────────────

/// Map a `#RRGGBB` hex color to the closest colored-circle emoji.
pub(crate) fn hex_to_dot(hex: &str) -> &'static str {
    let s = hex.trim_start_matches('#');
    // `get`, not slicing: a non-ASCII colour from the config must not panic.
    let Some(Ok(n)) = s.get(..6).map(|rgb| u32::from_str_radix(rgb, 16)) else {
        return "🗑️";
    };
    let r = ((n >> 16) & 0xff) as f32;
    let g = ((n >> 8) & 0xff) as f32;
    let b = (n & 0xff) as f32;

    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let chroma = max - min;

    if chroma < 40.0 {
        return "⚫";
    }

    let hue = if max == r {
        let h = 60.0 * (g - b) / chroma;
        if h < 0.0 {
            h + 360.0
        } else {
            h
        }
    } else if max == g {
        60.0 * ((b - r) / chroma + 2.0)
    } else {
        60.0 * ((r - g) / chroma + 4.0)
    };

    // Brown is dark orange (hue ~15–40°, low brightness).
    match hue as u32 {
        330..=360 | 0..=14 => "🔴",
        15..=40 if max < 180.0 => "🟤",
        15..=75 => "🟡",
        76..=165 => "🟢",
        166..=255 => "🔵",
        _ => "🟣",
    }
}

/// The reminder message. Once someone confirmed, `confirmed_by` replaces the
/// call to action, so the message itself shows that it is taken care of.
pub(crate) fn build_reminder(
    pickups: &[Pickup],
    pickup_date: NaiveDate,
    colors: &HashMap<String, String>,
    confirmed_by: Option<&str>,
) -> (String, String) {
    let day = pickup_date.format("%A, %-d %b").to_string();
    let day_pickups: Vec<&Pickup> = pickups
        .iter()
        .filter(|pickup| pickup.date == pickup_date)
        .collect();

    let plain_bins = day_pickups
        .iter()
        .map(|pickup| {
            let dot = colors
                .get(&pickup.label)
                .map(|color| hex_to_dot(color))
                .unwrap_or("🗑️");
            format!("{dot} {}", pickup.label)
        })
        .collect::<Vec<_>>()
        .join("\n");
    let html_bins = day_pickups
        .iter()
        .map(|pickup| {
            let dot = colors
                .get(&pickup.label)
                .map(|color| hex_to_dot(color))
                .unwrap_or("🗑️");
            format!("{dot} {}", escape_html(&pickup.label))
        })
        .collect::<Vec<_>>()
        .join("<br>");
    let bin_word = if day_pickups.len() == 1 {
        "bin"
    } else {
        "bins"
    };

    let (footer_plain, footer_html) = match confirmed_by {
        Some(names) => (
            format!("✅ Done by {names}"),
            format!("✅ <strong>Done</strong> by {}", escape_html(names)),
        ),
        None => (
            format!("@room 🌙 Put the {bin_word} out tonight.\n👉 Tap ✅ when done."),
            format!("@room 🌙 Put the {bin_word} out tonight.<br>👉 Tap ✅ when done."),
        ),
    };
    let plain = format!("🚛 Garbage pickup tomorrow\n📅 {day}\n\n{plain_bins}\n\n{footer_plain}");
    let html = format!(
        "🚛 <strong>Garbage pickup tomorrow</strong><br>📅 <strong>{day}</strong><br><br>{html_bins}<br><br>{footer_html}"
    );
    (plain, html)
}

pub(crate) const DONE_REACTIONS: &[&str] = &["✅", "✔", "☑"];

/// Whether a reaction key confirms the reminder.
pub(crate) fn is_done_reaction(key: &str) -> bool {
    reaction::is_one_of(key, DONE_REACTIONS)
}

/// A reminder: it mentions `@room`.
pub(crate) fn reminder_message(plain: &str, html: &str) -> Message {
    Message::html(plain, html).mention_room()
}

/// The edit of a reminder or a follow-up (`event_id`) to `plain`/`html`, as the live messages
/// send it ([`Reminders`]). The original already mentioned `@room`: the edit does not notify
/// everyone again.
#[cfg(test)]
pub(crate) fn reminder_edit(plain: &str, html: &str, event_id: &EventId) -> Message {
    let notify = Notify::OnlyNew {
        before: Default::default(),
        room: true,
    };
    Message::html(plain, html)
        .mention_room()
        .edit(event_id, notify)
}

/// The follow-up when nobody confirmed: a reply to the reminder `event_id`, mentioning `@room`.
pub(crate) fn followup_message(plain: &str, html: &str, event_id: &EventId) -> Message {
    Message::html(plain, html).mention_room().reply_to(event_id)
}

/// The answer to a `!garbage` command.
pub(crate) fn reply_message(plain: String, html: String) -> Message {
    Message::html(plain, html)
}
