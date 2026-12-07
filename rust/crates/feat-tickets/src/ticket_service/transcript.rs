//! Transcripts (§6.10): message normalisation, the plain-text file (Discord previews a `.txt`; an HTML file shows as
//! source code), the history reader and the summary embed.

use std::sync::LazyLock;

use bot_core::App;
use bot_core::adapters::user_tag;
use bot_core::custom_embed::is_http_url;
use bot_core::embed_builder::guild_embed;
use bot_core::permissions::permission_names;
use bot_db::GuildSettings;
use bot_util::jsre::JsRegex;
use bot_util::text::{clamp_text, format_number};
use bot_util::time::{discord_timestamp, is_valid_time_zone, zoned_parts_ms};
use serde::{Deserialize, Serialize};
use serenity::all::{ChannelId, Guild, GuildChannel, GuildId, Message, MessageId, MessageType, User, UserId};
use serenity::builder::{CreateAttachment, CreateEmbed};

use super::db::TicketFull;
use super::io::{io, sf};
use super::rules::{IoError, MAX_TRANSCRIPT_BYTES, MAX_TRANSCRIPT_MESSAGES, TRANSCRIPT_DEADLINE_MS, TRANSCRIPT_PAGE_SIZE, describe_discord_error, format_ticket_number};

/// `escapeHtml(s)`: `& < > " '` escaped.
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// `formatBytes(n)`: '512 B', '1.2 KB', '3.4 MB' (base 1024, one decimal).
pub fn format_bytes(n: f64) -> String {
    let v = if n.is_finite() { n.max(0.0) } else { 0.0 };
    let k = 1024.0;
    if v < k {
        return format!("{} B", v.floor());
    }
    let fixed = to_fixed_1;
    if v < k * k {
        return format!("{} KB", fixed(v / k));
    }
    if v < k * k * k {
        return format!("{} MB", fixed(v / (k * k)));
    }
    format!("{} GB", fixed(v / (k * k * k)))
}

/// A transcript attachment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EntryAttachment {
    pub name: String,
    pub url: String,
    pub size: u64,
}

/// A field of a transcript embed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EntryField {
    pub name: String,
    pub value: String,
}

/// A transcript embed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EntryEmbed {
    pub title: String,
    pub description: String,
    pub fields: Vec<EntryField>,
    pub footer: String,
}

/// One message as a plain transcript entry (`normalizeMessage`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: String,
    pub author_id: String,
    pub author_name: String,
    pub author_tag: String,
    pub bot: bool,
    pub created_timestamp: Option<i64>,
    pub edited_timestamp: Option<i64>,
    pub system: bool,
    pub system_label: String,
    pub content: String,
    pub reply_to_id: Option<String>,
    pub attachments: Vec<EntryAttachment>,
    pub embeds: Vec<EntryEmbed>,
    pub stickers: Vec<String>,
}

static MENTION_RE: LazyLock<JsRegex> = LazyLock::new(|| JsRegex::new(r"<@!?(\d+)>|<@&(\d+)>|<#(\d+)>|<a?:(\w+):\d+>|<t:(-?\d+)(?::[tTdDfFR])?>", "g"));

fn system_label(kind: MessageType) -> Option<&'static str> {
    Some(match kind {
        MessageType::PinsAdd => "pinned a message",
        MessageType::MemberJoin => "joined the server",
        MessageType::ThreadCreated => "started a thread",
        MessageType::GroupRecipientAddition => "added someone",
        MessageType::GroupRecipientRemoval => "removed someone",
        MessageType::GroupNameUpdate => "changed the channel name",
        MessageType::GroupIconUpdate => "changed the channel icon",
        _ => return None,
    })
}

/// discord.js `message.system`: every type but Default, Reply, ChatInputCommand and ContextMenuCommand.
pub fn is_system(kind: MessageType) -> bool {
    !matches!(kind, MessageType::Regular | MessageType::InlineReply | MessageType::ChatInputCommand | MessageType::ContextMenuCommand)
}

fn display_of(nick: Option<&str>, user: &User) -> String {
    nick.filter(|n| !n.is_empty()).map(str::to_string).or_else(|| user.global_name.clone()).unwrap_or_else(|| user.name.clone())
}

/// `normalizeMessage(message, guild)`: mentions and emoji are resolved to text in a single pass, so a substituted name
/// is never expanded again.
pub fn normalize_message(message: &Message, guild: Option<&Guild>) -> Entry {
    let resolved = MENTION_RE.replace_all_with(&message.content, |m, t| {
        let g = |i| m.group(t, i);
        if let Some(user) = g(1) {
            let mentioned = message.mentions.iter().find(|u| u.id.to_string() == user);
            let name = mentioned
                .and_then(|u| u.member.as_ref().map(|pm| display_of(pm.nick.as_deref(), u)))
                .or_else(|| mentioned.map(|u| u.name.clone()))
                .or_else(|| {
                    let id = UserId::new(sf(&user)?);
                    guild.and_then(|g| g.members.get(&id)).map(|mem| display_of(mem.nick.as_deref(), &mem.user))
                })
                .unwrap_or(user);
            return format!("@{name}");
        }
        if let Some(role) = g(2) {
            let name = sf(&role).and_then(|r| guild.and_then(|g| g.roles.get(&r.into()).map(|x| x.name.clone()))).unwrap_or_else(|| "deleted-role".into());
            return format!("@{name}");
        }
        if let Some(chan) = g(3) {
            let name = sf(&chan).and_then(|c| guild.and_then(|g| g.channels.get(&ChannelId::new(c)).map(|x| x.name.clone()))).unwrap_or_else(|| "deleted-channel".into());
            return format!("#{name}");
        }
        if let Some(emoji) = g(4) {
            return format!(":{emoji}:");
        }
        let whole = m.text(t);
        let stamp: f64 = g(5).and_then(|s| s.parse().ok()).unwrap_or(f64::NAN);
        bot_util::js::to_iso_string(stamp * 1000.0).unwrap_or(whole)
    });
    let author = &message.author;
    let system = is_system(message.kind);
    Entry {
        id: message.id.to_string(),
        author_id: author.id.to_string(),
        author_name: display_of(message.member.as_ref().and_then(|m| m.nick.as_deref()), author),
        author_tag: user_tag(author),
        bot: author.bot,
        created_timestamp: Some(message.timestamp.timestamp_millis()),
        edited_timestamp: message.edited_timestamp.map(|t| t.timestamp_millis()),
        system,
        system_label: if system { system_label(message.kind).unwrap_or("system message").to_string() } else { String::new() },
        content: clamp_text(&resolved, 4000),
        reply_to_id: message.message_reference.as_ref().and_then(|r| r.message_id).map(|m| m.to_string()),
        attachments: message
            .attachments
            .iter()
            .filter(|a| is_http_url(&a.url))
            .map(|a| EntryAttachment { name: clamp_text(&a.filename, 200), url: a.url.clone(), size: u64::from(a.size) })
            .collect(),
        embeds: message
            .embeds
            .iter()
            .map(|e| EntryEmbed {
                title: clamp_text(e.title.as_deref().unwrap_or(""), 256),
                description: clamp_text(e.description.as_deref().unwrap_or(""), 4096),
                fields: e.fields.iter().take(25).map(|f| EntryField { name: clamp_text(&f.name, 256), value: clamp_text(&f.value, 1024) }).collect(),
                footer: clamp_text(e.footer.as_ref().map(|f| f.text.as_str()).unwrap_or(""), 2048),
            })
            .collect(),
        stickers: message.sticker_items.iter().map(|s| clamp_text(&s.name, 100)).collect(),
    }
}

const TRANSCRIPT_RULE: &str = "────────────────────────────────────────────────";

/// Ticket and server details of a transcript.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptMeta {
    pub num: String,
    pub guild_name: String,
    pub channel_name: String,
    pub panel_name: String,
    pub owner_tag: String,
    pub owner_id: String,
    pub opened_at: Option<f64>,
    pub claimed_tag: String,
    pub closed_at: Option<f64>,
    pub reason: String,
    /// `null`, `'limit'` or `'time'`.
    pub truncated: Option<String>,
    pub generated_at: Option<f64>,
    pub generated_by_tag: String,
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sept", "Oct", "Nov", "Dec"];

/// `new Intl.DateTimeFormat('en-GB', { timeZone, dateStyle: 'medium', timeStyle: 'short' }).format(ms)`.
pub fn format_en_gb(ms: f64, tz: &str) -> String {
    let p = zoned_parts_ms(ms, tz);
    let month = MONTHS.get((p.month as usize).saturating_sub(1)).copied().unwrap_or("Jan");
    format!("{} {month} {}, {:02}:{:02}", p.day, p.year, p.hour, p.minute)
}

/// The rendered transcript: the text, and how many messages it holds and left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedTranscript {
    pub text: String,
    pub included: usize,
    pub omitted: usize,
}

/// The lines of `s`, with `\r\n` and `\r` read as line breaks.
fn text_lines(s: &str) -> Vec<String> {
    s.replace("\r\n", "\n").replace('\r', "\n").split('\n').map(str::to_string).collect()
}

/// Every line of `s` behind `prefix`, trailing spaces removed.
fn indent_lines(s: &str, prefix: &str) -> String {
    text_lines(s).iter().map(|l| format!("{prefix}{l}").trim_end_matches(' ').to_string()).collect::<Vec<_>>().join("\n")
}

/// `renderTranscriptText(meta, entries, { timeZone, maxBytes })`: a plain-text transcript, so Discord shows a readable
/// preview. When the file would exceed `max_bytes` the oldest messages are dropped and the header says so.
pub fn render_transcript_text(meta: &TranscriptMeta, entries: &[Entry], time_zone: &str, max_bytes: usize) -> RenderedTranscript {
    let tz = if is_valid_time_zone(time_zone) { time_zone.to_string() } else { "UTC".to_string() };
    let fmt_time = |ms: Option<f64>| match ms {
        Some(v) if v.is_finite() && bot_util::js::to_iso_string(v).is_some() => format_en_gb(v, &tz),
        _ => "—".to_string(),
    };
    let names: std::collections::HashMap<&str, &str> = entries.iter().map(|e| (e.id.as_str(), e.author_name.as_str())).collect();

    let block = |e: &Entry| -> String {
        let tag = if !e.author_tag.is_empty() && e.author_tag != e.author_name { format!(" ({})", e.author_tag) } else { String::new() };
        let edited = match e.edited_timestamp {
            Some(t) if t != 0 => format!(" (edited {})", fmt_time(Some(t as f64))),
            _ => String::new(),
        };
        let mut out = vec![format!(
            "{}{tag}{} · {}{edited}",
            e.author_name,
            if e.bot { " [BOT]" } else { "" },
            fmt_time(e.created_timestamp.map(|t| t as f64)),
        )];
        if let Some(r) = e.reply_to_id.as_deref().filter(|r| !r.is_empty()) {
            out.push(format!("  ↪ replying to {}", names.get(r).copied().unwrap_or("an earlier message")));
        }
        if e.system {
            out.push(format!("  * {}", if e.system_label.is_empty() { "system message" } else { &e.system_label }));
        }
        if !e.content.is_empty() {
            out.push(indent_lines(&e.content, "  "));
        }
        for em in &e.embeds {
            if !em.title.is_empty() {
                out.push(indent_lines(&em.title, "  │ "));
            }
            if !em.description.is_empty() {
                out.push(indent_lines(&em.description, "  │ "));
            }
            for f in &em.fields {
                out.push(indent_lines(&format!("{}: {}", f.name, f.value), "  │ "));
            }
            if !em.footer.is_empty() {
                out.push(indent_lines(&em.footer, "  │ "));
            }
        }
        for a in &e.attachments {
            let size = if a.size != 0 { format!(" ({})", format_bytes(a.size as f64)) } else { String::new() };
            let url = if is_http_url(&a.url) { format!(" {}", a.url) } else { String::new() };
            out.push(format!("  📎 {}{size}{url}", a.name));
        }
        for s in &e.stickers {
            out.push(format!("  🏷️ Sticker: {s}"));
        }
        format!("{}\n\n", out.join("\n"))
    };

    let closed = meta.closed_at.filter(|c| *c != 0.0 && !c.is_nan()).map(|c| fmt_time(Some(c))).unwrap_or_else(|| "—".into());
    let head = |omitted: usize| -> String {
        let or_dash = |s: &str| if s.is_empty() { "—".to_string() } else { s.to_string() };
        let rows: [(&str, String); 9] = [
            ("Server", meta.guild_name.clone()),
            ("Channel", format!("#{}", meta.channel_name)),
            ("Panel", or_dash(&meta.panel_name)),
            ("Opened by", format!("{} ({})", meta.owner_tag, meta.owner_id)),
            ("Opened", fmt_time(meta.opened_at)),
            ("Claimed by", or_dash(&meta.claimed_tag)),
            ("Closed", closed.clone()),
            ("Reason", or_dash(&meta.reason)),
            ("Times", tz.clone()),
        ];
        let pad = " ".repeat(12);
        let body = rows
            .iter()
            .map(|(k, v)| format!("{:<12}{}", format!("{k}:"), text_lines(v).join(&format!("\n{pad}"))))
            .collect::<Vec<_>>()
            .join("\n");
        let mut notes: Vec<String> = Vec::new();
        if omitted > 0 {
            notes.push(format!("{omitted} earlier messages are not included (file size limit)."));
        }
        if meta.truncated.as_deref() == Some("limit") {
            notes.push(format!("Only the last {MAX_TRANSCRIPT_MESSAGES} messages are included."));
        }
        if meta.truncated.as_deref() == Some("time") {
            notes.push("The transcript stopped early (time limit); older messages are missing.".into());
        }
        let notes_text: String = notes.iter().map(|n| format!("\n! {n}")).collect();
        format!(
            "Ticket #{} transcript\n{TRANSCRIPT_RULE}\n{body}\n{notes_text}{}{TRANSCRIPT_RULE}\n\n",
            meta.num,
            if notes.is_empty() { "" } else { "\n" }
        )
    };
    let foot = |included: usize| -> String {
        format!(
            "{TRANSCRIPT_RULE}\nGenerated {} by {} · {included} message(s)\nAttachment links point to Discord and may stop working.\n",
            fmt_time(meta.generated_at),
            meta.generated_by_tag
        )
    };

    let blocks: Vec<String> = entries.iter().map(block).collect();
    let fixed = head(entries.len()).len() + foot(entries.len()).len() + 512;
    let mut sum = 0;
    let mut start = entries.len();
    for i in (0..entries.len()).rev() {
        let b = blocks[i].len();
        if fixed + sum + b > max_bytes {
            break;
        }
        sum += b;
        start = i;
    }
    let included = entries.len() - start;
    let omitted = start;
    RenderedTranscript { text: format!("{}{}{}", head(omitted), blocks[start..].concat(), foot(included)), included, omitted }
}

/// [`render_transcript_text`] with the JS defaults (`UTC`, 8 MiB).
pub fn render_transcript_text_default(meta: &TranscriptMeta, entries: &[Entry]) -> RenderedTranscript {
    render_transcript_text(meta, entries, "UTC", MAX_TRANSCRIPT_BYTES)
}

/// `fetchTranscriptMessages(channel, { max, deadlineMs })`: the channel history (100 per request, newest first),
/// returned chronologically, and whether it was cut (`limit` / `time`).
pub async fn fetch_transcript_messages(app: &App, channel_id: ChannelId, max: usize, deadline_ms: u64) -> Result<(Vec<Message>, Option<&'static str>), IoError> {
    let mut out: Vec<Message> = Vec::new();
    let mut before: Option<MessageId> = None;
    let mut truncated = None;
    let start = app.clock().now_ms();
    let io = io(app);
    loop {
        let batch = io.fetch_messages(channel_id, before, TRANSCRIPT_PAGE_SIZE).await?;
        let full = batch.len() >= usize::from(TRANSCRIPT_PAGE_SIZE);
        let last = batch.last().map(|m| m.id);
        out.extend(batch);
        if out.len() > max || (out.len() == max && full) {
            truncated = Some("limit");
            break;
        }
        if !full {
            break;
        }
        if app.clock().now_ms() - start > deadline_ms as i64 {
            truncated = Some("time");
            break;
        }
        before = last;
    }
    out.truncate(max);
    out.reverse();
    Ok((out, truncated))
}

/// A built transcript: the file (twice: the channel copy and the DM copy), its summary embed and counts.
#[derive(Debug, Clone)]
pub struct Transcript {
    pub file: CreateAttachment,
    pub dm_file: CreateAttachment,
    pub text: String,
    pub embed: CreateEmbed,
    pub count: usize,
    pub truncated: Option<&'static str>,
    pub omitted: usize,
}

fn ms_of(dt: &chrono::DateTime<chrono::Utc>) -> f64 {
    dt.timestamp_millis() as f64
}

/// The transcript embed (`📄 Ticket #0001 transcript` with its fields).
pub fn transcript_embed(t: &TicketFull, settings: Option<&GuildSettings>, deleted_by: Option<&str>, included: usize, omitted: usize) -> CreateEmbed {
    let tk = &t.ticket;
    let num = format_ticket_number(i64::from(tk.number));
    let mut e = guild_embed(settings, Some(&format!("📄 Ticket #{num} transcript")), None, None)
        .field("Opened by", format!("<@{}>", tk.owner_id), true)
        .field("Claimed by", tk.claimed_by_id.as_ref().map(|c| format!("<@{c}>")).unwrap_or_else(|| "—".into()), true)
        .field("Closed by", tk.closed_by_id.as_ref().map(|c| format!("<@{c}>")).unwrap_or_else(|| "—".into()), true);
    if let Some(d) = deleted_by {
        e = e.field("Deleted by", format!("<@{d}>"), true);
    }
    let panel_name = t.panel.as_ref().map(|p| p.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| "—".into());
    let messages = if omitted > 0 {
        format!("{} (+{} omitted)", format_number(included as f64), format_number(omitted as f64))
    } else {
        format_number(included as f64)
    };
    e = e
        .field("Panel", clamp_text(&panel_name, 1024), true)
        .field("Opened", discord_timestamp(&tk.created_at, "f"), true)
        .field("Closed", tk.closed_at.as_ref().map(|c| discord_timestamp(c, "f")).unwrap_or_else(|| "—".into()), true)
        .field("Messages", messages, true);
    if let Some(r) = tk.reason.as_deref().filter(|r| !r.is_empty()) {
        e = e.field("Reason", clamp_text(r, 1024), false);
    }
    e
}

/// Who generated a transcript (`generatedBy` / `deletedBy`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub id: String,
    pub tag: String,
}

/// `buildTranscript({ guild, ticket, channel, settings, generatedBy, deletedBy })`: the file and its summary embed, or a
/// short reason.
pub async fn build_transcript(
    app: &App,
    guild_id: GuildId,
    t: &TicketFull,
    channel: &GuildChannel,
    settings: Option<&GuildSettings>,
    generated_by: Option<&Person>,
    deleted_by: Option<&Person>,
) -> Result<Transcript, String> {
    let missing = super::io::missing_in_channel(app, guild_id, channel, &["ViewChannel", "ReadMessageHistory"]);
    if !missing.is_empty() {
        return Err(format!("missing {}", permission_names(&missing).join(", ")));
    }
    let (messages, truncated) = match fetch_transcript_messages(app, channel.id, MAX_TRANSCRIPT_MESSAGES, TRANSCRIPT_DEADLINE_MS).await {
        Ok(v) => v,
        Err(e) => {
            bot_util::log_warn!(format!("tickets: building a transcript failed: {}", e.message));
            return Err(describe_discord_error(&e));
        }
    };
    let guild = bot_core::interaction_helpers::cached_guild(app, guild_id);
    let entries: Vec<Entry> = messages.iter().map(|m| normalize_message(m, guild.as_ref())).collect();
    let tk = &t.ticket;
    let owner = match sf(&tk.owner_id) {
        Some(id) => tokio::time::timeout(std::time::Duration::from_millis(3000), io(app).fetch_user(UserId::new(id))).await.ok().and_then(Result::ok),
        None => None,
    };
    let claimed = tk.claimed_by_id.as_deref().and_then(sf).and_then(|id| guild.as_ref().and_then(|g| g.members.get(&UserId::new(id)).map(|m| user_tag(&m.user))));
    let num = format_ticket_number(i64::from(tk.number));
    let tz = settings.map(|s| s.timezone.clone()).filter(|z| is_valid_time_zone(z)).unwrap_or_else(|| "UTC".into());
    let meta = TranscriptMeta {
        num: num.clone(),
        guild_name: guild.as_ref().map(|g| g.name.clone()).unwrap_or_default(),
        channel_name: channel.name.clone(),
        panel_name: t.panel.as_ref().map(|p| p.name.clone()).unwrap_or_default(),
        owner_tag: owner.as_ref().map(user_tag).unwrap_or_else(|| tk.owner_id.clone()),
        owner_id: tk.owner_id.clone(),
        opened_at: Some(ms_of(&tk.created_at)),
        claimed_tag: if tk.claimed_by_id.is_some() { claimed.unwrap_or_else(|| tk.claimed_by_id.clone().unwrap_or_default()) } else { String::new() },
        closed_at: tk.closed_at.as_ref().map(ms_of),
        reason: tk.reason.clone().unwrap_or_default(),
        truncated: truncated.map(str::to_string),
        generated_at: Some(app.clock().now_ms() as f64),
        generated_by_tag: generated_by.map(|p| p.tag.clone()).unwrap_or_else(|| "the bot".into()),
    };
    let r = render_transcript_text(&meta, &entries, &tz, MAX_TRANSCRIPT_BYTES);
    let name = format!("transcript-ticket-{num}.txt");
    let description = format!("Ticket #{num} transcript");
    let file = CreateAttachment::bytes(r.text.clone().into_bytes(), name).description(description);
    let embed = transcript_embed(t, settings, deleted_by.map(|p| p.id.as_str()), r.included, r.omitted);
    Ok(Transcript { dm_file: file.clone(), file, text: r.text, embed, count: r.included, truncated, omitted: r.omitted })
}

/// `Number.prototype.toFixed(1)`: the nearest one-decimal value, a tie going to the larger one.
pub fn to_fixed_1(x: f64) -> String {
    let scaled = x * 10.0;
    if scaled.fract() == 0.5 {
        return format!("{:.1}", scaled.ceil() / 10.0);
    }
    format!("{x:.1}")
}
