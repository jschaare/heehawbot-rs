//! Builds the messages shown for the player, within Discord's size limits.

use std::sync::Arc;

use poise::serenity_prelude as serenity;
use serenity::all::{ButtonStyle, CreateActionRow, CreateButton, CreateEmbed, CreateEmbedFooter};

use super::player::QueuedTrack;

/// Limit the displayed number of upcoming songs to avoid overflowing the message
const UP_NEXT_LIMIT: usize = 5;
const UP_NEXT_TITLE_LIMIT: usize = 100;
const TITLE_LIMIT: usize = 256;
const FIELD_LIMIT: usize = 1024;
const MORE_RESERVE: usize = 24;

/// Discord counts UTF-16 units
fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

pub fn truncate(text: &str, limit: usize) -> String {
    if length(text) <= limit {
        return text.to_string();
    }
    let mut used = 1;
    let mut short: String = text
        .chars()
        .take_while(|c| {
            used += c.len_utf16();
            used <= limit
        })
        .collect();
    short.push('…');
    short
}

fn escape_link_text(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
}

fn escape_link_url(url: &str) -> String {
    url.replace('(', "%28").replace(')', "%29")
}

fn up_next(upcoming: &[Arc<QueuedTrack>]) -> Option<String> {
    if upcoming.is_empty() {
        return None;
    }

    let mut listing = String::new();
    let mut shown = 0;
    for track in upcoming.iter().take(UP_NEXT_LIMIT) {
        let title = escape_link_text(&truncate(&track.title, UP_NEXT_TITLE_LIMIT));
        let number = shown + 1;
        let fits = |line: &str| length(&listing) + length(line) + MORE_RESERVE <= FIELD_LIMIT;

        let plain = format!("{number}. {title}\n");
        let linked = format!("{number}. [{title}]({})\n", escape_link_url(&track.url));
        let line = if !track.url.is_empty() && fits(&linked) {
            linked
        } else if fits(&plain) {
            plain
        } else {
            break;
        };
        listing.push_str(&line);
        shown += 1;
    }
    if upcoming.len() > shown {
        listing.push_str(&format!("+{} more", upcoming.len() - shown));
    }
    Some(listing)
}

fn song_embed(track: &QueuedTrack, title: &str, footer: &str) -> CreateEmbed {
    let mut embed = CreateEmbed::default()
        .title(truncate(title, TITLE_LIMIT))
        .footer(
            CreateEmbedFooter::new(format!("{footer} {}", track.requester_name))
                .icon_url(&track.requester_icon),
        );
    if !track.url.is_empty() {
        embed = embed.url(&track.url);
    }
    if !track.thumbnail.is_empty() {
        embed = embed.thumbnail(&track.thumbnail);
    }
    embed
}

/// Embed showing the current state of the player queue, also has basic controls
pub fn player_message(
    tracks: &[Arc<QueuedTrack>],
    paused: bool,
) -> (CreateEmbed, Vec<CreateActionRow>) {
    let embed = match tracks.split_first() {
        Some((current, upcoming)) => {
            let icon = if paused { "⏸️" } else { "▶️" };
            let embed = song_embed(
                current,
                &format!("{icon} {}", current.title),
                "Requested by",
            );
            match up_next(upcoming) {
                Some(listing) => embed.field("Up next", listing, false),
                None => embed,
            }
        }
        None => CreateEmbed::default().title("Nothing playing"),
    };

    let idle = tracks.is_empty();
    let buttons = CreateActionRow::Buttons(vec![
        button("player:pause", "Pause", ButtonStyle::Secondary, idle),
        button("player:play", "Play", ButtonStyle::Secondary, idle),
        button("player:skip", "Skip", ButtonStyle::Secondary, idle),
        button("player:clear", "Clear", ButtonStyle::Danger, idle),
    ]);

    (embed, vec![buttons])
}

fn button(id: &str, label: &str, style: ButtonStyle, disabled: bool) -> CreateButton {
    CreateButton::new(id)
        .label(label)
        .style(style)
        .disabled(disabled)
}

pub fn searching_embed(query: &str) -> CreateEmbed {
    CreateEmbed::default()
        .title("Searching...")
        .field("Query", truncate(query, FIELD_LIMIT), false)
}

/// Embed for displaying info about newly queued tracks
pub fn queued_embed(track: &QueuedTrack) -> CreateEmbed {
    song_embed(track, &track.title, "Queued by")
}

pub fn failed_embed(track: &QueuedTrack, reason: &str) -> CreateEmbed {
    let mut embed = CreateEmbed::default()
        .title(truncate(&format!("Skipped: {}", track.title), TITLE_LIMIT))
        .description(reason);
    if !track.url.is_empty() {
        embed = embed.url(&track.url);
    }
    embed
}
