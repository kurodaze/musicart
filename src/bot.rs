//! One Discord bot: its gateway connection, voice manager, and the commands, as slash or prefix commands.

use crate::config;
use crate::eq::{self, Preset};
use crate::player::{self, Current, Guild, Loop};
use crate::source::{self, Found, clock};
use serenity::all::{
    ButtonStyle, ChannelId, Client, Command, CommandDataOptionValue, CommandInteraction,
    CommandOptionType, ComponentInteraction, Context, CreateActionRow, CreateAllowedMentions,
    CreateButton, CreateCommand, CreateCommandOption, CreateEmbed, CreateEmbedFooter,
    CreateInteractionResponse, CreateInteractionResponseFollowup, CreateInteractionResponseMessage,
    CreateMessage, EditInteractionResponse, EditMessage, EventHandler, GatewayIntents, GuildId,
    Http, Interaction, InteractionContext, Message, MessageId, Ready, RoleId, ShardManager,
    ShardMessenger, UnavailableGuild, UserId, VoiceState,
};
use serenity::async_trait;
use songbird::driver::Bitrate;
use songbird::tracks::TrackHandle;
use songbird::{SerenityInit, Songbird};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

/// Only used when songbird has to re-encode (Spotify, volume, EQ): above YouTube's ~130 kbps, so it adds no audible loss.
const REENCODE_BITRATE: i32 = 144_000;

/// Shared by all bots.
pub struct Settings {
    pub finder: source::Finder,
    pub idle_timeout: Duration,
    pub track_status: bool,
    pub announce_tracks: bool,
    /// empty = everyone controls playback
    pub dj_roles: Vec<RoleId>,
    pub stun: Option<String>,
    /// voice channel presence and playback control shared across all bots
    pub control: Mutex<Control>,
}

/// Coordinates voice channel occupancy and playback control across every bot in this process.
pub struct Control {
    has_dj: bool,
    /// each bot's Discord user ID, once logged in
    users: HashMap<String, UserId>,
    /// per-guild state for each bot, keyed by bot name
    guilds: HashMap<GuildId, BTreeMap<String, BotState>>,
    next_token: u64,
}

#[derive(Default)]
struct BotState {
    /// voice channel the bot is currently in
    channel: Option<ChannelId>,
    /// pending join while `play` is connecting/looking up: `(token, channel, summoner)`
    joining: Option<(u64, ChannelId, UserId)>,
    /// who brought the bot into voice
    summoner: Option<UserId>,
    /// non-DJs who have controlled this bot in its current channel while its summoner was away
    controllers: HashSet<UserId>,
}

impl BotState {
    fn effective_channel(&self) -> Option<ChannelId> {
        self.joining.map(|(_, c, _)| c).or(self.channel)
    }

    fn effective_summoner(&self) -> Option<UserId> {
        self.joining.map(|(_, _, u)| u).or(self.summoner)
    }
}

impl Control {
    pub fn new(has_dj: bool) -> Self {
        Self {
            has_dj,
            users: HashMap::new(),
            guilds: HashMap::new(),
            next_token: 0,
        }
    }

    pub fn set_user(&mut self, bot: &str, user: UserId) {
        self.users.insert(bot.into(), user);
    }

    fn state(&self, guild: GuildId, bot: &str) -> Option<&BotState> {
        self.guilds.get(&guild)?.get(bot)
    }

    fn state_mut(&mut self, guild: GuildId, bot: &str) -> &mut BotState {
        self.guilds
            .entry(guild)
            .or_default()
            .entry(bot.into())
            .or_default()
    }

    fn state_mut_existing(&mut self, guild: GuildId, bot: &str) -> Option<&mut BotState> {
        self.guilds.get_mut(&guild)?.get_mut(bot)
    }

    fn bot_label(&self, bot: &str) -> String {
        match self.users.get(bot) {
            Some(id) => format!("<@{id}>"),
            None => bot.to_string(),
        }
    }

    /// Another bot already in or joining `channel` in `guild`.
    fn other_in_channel(
        &self,
        guild: GuildId,
        except_bot: &str,
        channel: ChannelId,
    ) -> Option<&str> {
        let bots = self.guilds.get(&guild)?;
        bots.iter()
            .find(|(name, state)| {
                name.as_str() != except_bot && state.effective_channel() == Some(channel)
            })
            .map(|(name, _)| name.as_str())
    }

    /// Another bot in `guild` that `user` is currently controlling in their voice channel.
    fn controlling_other(
        &self,
        guild: GuildId,
        except_bot: &str,
        user: UserId,
        user_in: Option<ChannelId>,
        channel_of: &impl Fn(UserId) -> Option<ChannelId>,
    ) -> Option<&str> {
        let user_ch = user_in?;
        let bots = self.guilds.get(&guild)?;
        for (name, state) in bots {
            if name == except_bot {
                continue;
            }
            let Some(ch) = state.effective_channel() else {
                continue;
            };
            if ch != user_ch {
                continue;
            }
            let summoner_here = state
                .effective_summoner()
                .filter(|&s| channel_of(s) == Some(ch));
            let controlling = match summoner_here {
                Some(s) => s == user,
                None => state.controllers.contains(&user),
            };
            if controlling {
                return Some(name.as_str());
            }
        }
        None
    }

    /// Releases `user`'s summoner and controller ownership on every other bot in `guild`.
    fn release_other(&mut self, guild: GuildId, keep_bot: &str, user: UserId) {
        let Some(bots) = self.guilds.get_mut(&guild) else {
            return;
        };
        for (name, state) in bots {
            if name == keep_bot {
                continue;
            }
            if state.summoner == Some(user) {
                state.summoner = None;
            }
            state.controllers.remove(&user);
        }
    }

    /// Checks whether `bot` may join `channel` and reserves the join until `finish_join` or
    /// `cancel_join`. Returns `Ok(None)` if `bot` is already joining `channel`.
    pub fn begin_join(
        &mut self,
        guild: GuildId,
        bot: &str,
        channel: ChannelId,
        user: UserId,
        busy: Option<ChannelId>,
        is_dj: bool,
    ) -> Result<Option<u64>, String> {
        if !is_dj && let Some(other) = self.other_in_channel(guild, bot, channel) {
            let label = self.bot_label(other);
            return Err(match self.has_dj {
                true => format!(
                    "{label} is already in <#{channel}>. Only DJs can bring another bot in."
                ),
                false => format!(
                    "{label} is already in <#{channel}>. Only one bot can be in a voice channel."
                ),
            });
        }
        if let Some(mine) = busy {
            return Err(format!(
                "I'm busy in <#{mine}>. Join there, or ask another bot."
            ));
        }
        if let Some((_, joining_ch, _)) = self.state(guild, bot).and_then(|s| s.joining) {
            if joining_ch != channel {
                return Err(format!(
                    "I'm busy in <#{joining_ch}>. Join there, or ask another bot."
                ));
            }
            return Ok(None);
        }
        let token = self.next_token;
        self.next_token += 1;
        self.state_mut(guild, bot).joining = Some((token, channel, user));
        Ok(Some(token))
    }

    pub fn finish_join(
        &mut self,
        guild: GuildId,
        bot: &str,
        token: u64,
        channel: ChannelId,
        user: UserId,
        is_dj: bool,
    ) {
        let Some(state) = self.state_mut_existing(guild, bot) else {
            return;
        };
        if !state.joining.is_some_and(|(t, _, _)| t == token) {
            return;
        }
        state.joining = None;
        state.channel = Some(channel);
        state.summoner = Some(user);
        state.controllers.clear();
        if !is_dj {
            self.release_other(guild, bot, user);
        }
    }

    pub fn cancel_join(&mut self, guild: GuildId, bot: &str, token: u64) {
        if let Some(state) = self.state_mut_existing(guild, bot)
            && state.joining.is_some_and(|(t, _, _)| t == token)
        {
            state.joining = None;
        }
    }

    /// Checks whether non-DJ `user` may control `bot`, enforces single-bot control, and records
    /// `user` as controlling `bot` (releasing any other bot they previously owned).
    pub fn authorize(
        &mut self,
        guild: GuildId,
        bot: &str,
        user: UserId,
        channel_of: impl Fn(UserId) -> Option<ChannelId>,
    ) -> Result<(), String> {
        let user_in = channel_of(user);
        let (bot_ch, summoner_here) = self
            .state(guild, bot)
            .map(|s| {
                let ch = s.effective_channel();
                let summoner = s
                    .effective_summoner()
                    .filter(|&u| ch.is_some() && channel_of(u) == ch);
                (ch, summoner)
            })
            .unwrap_or((None, None));
        may_control(user, false, bot_ch, user_in, summoner_here, self.has_dj)?;
        if let Some(other) = self.controlling_other(guild, bot, user, user_in, &channel_of) {
            let label = self.bot_label(other);
            return Err(match self.has_dj {
                true => format!(
                    "You're already controlling {label}. Only DJs can control more than one bot at a time."
                ),
                false => format!(
                    "You're already controlling {label}. You can only control one bot at a time."
                ),
            });
        }
        if bot_ch.is_some() {
            if summoner_here != Some(user) {
                self.state_mut(guild, bot).controllers.insert(user);
            }
            self.release_other(guild, bot, user);
        }
        Ok(())
    }

    pub fn bot_voice_changed(&mut self, guild: GuildId, bot: &str, channel: Option<ChannelId>) {
        match channel {
            Some(ch) => {
                let state = self.state_mut(guild, bot);
                if state.channel.is_some_and(|old| old != ch) {
                    state.controllers.clear();
                }
                state.channel = Some(ch);
            }
            None => {
                if let Some(state) = self.state_mut_existing(guild, bot) {
                    state.channel = None;
                    state.summoner = None;
                    state.controllers.clear();
                }
            }
        }
    }

    pub fn user_voice_changed(
        &mut self,
        guild: GuildId,
        bot: &str,
        user: UserId,
        channel: Option<ChannelId>,
    ) {
        if let Some(state) = self.state_mut_existing(guild, bot)
            && state.channel.is_some_and(|bot_ch| channel != Some(bot_ch))
        {
            state.controllers.remove(&user);
        }
    }

    pub fn left(&mut self, guild: GuildId, bot: &str) {
        if let Some(state) = self.state_mut_existing(guild, bot) {
            state.channel = None;
            state.joining = None;
            state.summoner = None;
            state.controllers.clear();
        }
    }

    pub fn guild_deleted(&mut self, guild: GuildId, bot: &str) {
        if let Some(bots) = self.guilds.get_mut(&guild) {
            bots.remove(bot);
            if bots.is_empty() {
                self.guilds.remove(&guild);
            }
        }
    }
}

/// Releases a pending join reservation if `play` fails or is cancelled before finishing.
struct JoinGuard {
    settings: Arc<Settings>,
    guild: GuildId,
    bot: String,
    token: Option<u64>,
}

impl JoinGuard {
    fn finish(mut self, channel: ChannelId, user: UserId, is_dj: bool) {
        if let Some(token) = self.token.take() {
            self.settings
                .control
                .lock()
                .unwrap()
                .finish_join(self.guild, &self.bot, token, channel, user, is_dj);
        }
    }
}

impl Drop for JoinGuard {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            self.settings
                .control
                .lock()
                .unwrap()
                .cancel_join(self.guild, &self.bot, token);
        }
    }
}

pub struct Bot {
    pub name: String,
    prefix: String,
    pub settings: Arc<Settings>,
    pub songbird: Arc<Songbird>,
    pub guilds: Mutex<HashMap<GuildId, Guild>>,
    pub user: OnceLock<UserId>,
    pub shard: OnceLock<ShardMessenger>,
    http: OnceLock<Arc<Http>>,
    pub status: Mutex<Option<String>>,
    shards: OnceLock<Arc<ShardManager>>,
}

struct Handler(Arc<Bot>);

/// A command and where it came from.
struct Request {
    guild: GuildId,
    channel: ChannelId,
    user: UserId,
    roles: Vec<RoleId>,
    args: String,
}

const ALIASES: &[(&str, &str)] = &[
    ("p", "play"),
    ("s", "skip"),
    ("rewind", "replay"),
    ("q", "queue"),
    ("np", "nowplaying"),
    ("repeat", "loop"),
    ("die", "disconnect"),
    ("leave", "disconnect"),
];
/// Open to everyone when DJ roles are set.
const OPEN: &[&str] = &["play", "queue", "nowplaying", "help", "ping"];
/// Every command name, derived once from [`commands`].
static COMMAND_NAMES: LazyLock<Vec<String>> = LazyLock::new(|| {
    commands()
        .iter()
        .filter_map(|c| {
            serde_json::to_value(c).ok()?["name"]
                .as_str()
                .map(str::to_string)
        })
        .collect()
});

fn commands() -> Vec<CreateCommand> {
    let command = |name: &str, description: &str| {
        CreateCommand::new(name)
            .description(description)
            .contexts(vec![InteractionContext::Guild])
    };
    let option =
        |kind, name: &str, description: &str| CreateCommandOption::new(kind, name, description);
    vec![
        command("play", "Play a track or playlist, or add it to the queue").add_option(
            option(CommandOptionType::String, "track", "Link or search").required(true),
        ),
        command("skip", "Skip the current track"),
        command("prev", "Play the previous track again"),
        command(
            "replay",
            "Start this track over, or play the last one again",
        ),
        command("queue", "Show what's playing and what's next"),
        command("nowplaying", "Show the current track"),
        command("pause", "Pause"),
        command("resume", "Resume"),
        command("stop", "Stop and clear the queue, but stay in voice"),
        command("clear", "Clear the queue but keep playing"),
        command("remove", "Remove a track from the queue").add_option(
            option(
                CommandOptionType::Integer,
                "number",
                "Its number in the queue",
            )
            .required(true)
            .min_int_value(1),
        ),
        command("shuffle", "Shuffle the queue"),
        command("loop", "Loop this track or the queue").add_option(
            option(
                CommandOptionType::String,
                "mode",
                "Leave out to switch to the next mode",
            )
            .add_string_choice("off", "off")
            .add_string_choice("this track", "track")
            .add_string_choice("the queue", "queue"),
        ),
        command("seek", "Jump to a time in the current track").add_option(
            option(
                CommandOptionType::String,
                "time",
                "Like 1:30, 90, +30 or -10",
            )
            .required(true),
        ),
        command("volume", "Show or set the volume").add_option(
            option(
                CommandOptionType::Integer,
                "percent",
                "0 to 200, 100 is as is",
            )
            .min_int_value(0)
            .max_int_value(200),
        ),
        command("eq", "Show or set the EQ")
            .add_option(Preset::ALL.into_iter().fold(
                option(
                    CommandOptionType::String,
                    "preset",
                    "Leave out to see the current one",
                ),
                |option, p| option.add_string_choice(p.name(), p.name()),
            ))
            .add_option(option(
                CommandOptionType::String,
                "bands",
                "Your own, in dB for bass, low, mid, high and treble, like 6 2 0 -1 3",
            )),
        command("disconnect", "Clear the queue and leave voice"),
        command("help", "List the commands"),
        command("ping", "Check that the bot is alive"),
    ]
}

#[allow(clippy::result_large_err)] // serenity's error type
pub async fn client(
    name: &str,
    config: &config::Bot,
    settings: Arc<Settings>,
) -> serenity::Result<Client> {
    let mut intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;
    if !config.prefix.is_empty() {
        intents |= GatewayIntents::GUILD_MESSAGES | GatewayIntents::MESSAGE_CONTENT;
    }
    let songbird = Songbird::serenity_from_config(
        songbird::Config::default().stun_server(settings.stun.clone()),
    );
    let bot = Arc::new(Bot {
        name: name.into(),
        prefix: config.prefix.clone(),
        settings,
        songbird: songbird.clone(),
        guilds: Mutex::default(),
        user: OnceLock::new(),
        shard: OnceLock::new(),
        http: OnceLock::new(),
        status: Mutex::default(),
        shards: OnceLock::new(),
    });
    let client = Client::builder(&config.token, intents)
        .event_handler(Handler(bot.clone()))
        .register_songbird_with(songbird)
        .await?;
    let _ = bot.shards.set(client.shard_manager.clone());
    Ok(client)
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        let bot = &self.0;
        info!(
            "{}: logged in as {}, in {} servers",
            bot.name,
            ready.user.tag(),
            ready.guilds.len()
        );
        let first_ready = bot.user.set(ready.user.id).is_ok();
        bot.settings
            .control
            .lock()
            .unwrap()
            .set_user(&bot.name, ready.user.id);
        let _ = bot.shard.set(ctx.shard.clone());
        let _ = bot.http.set(ctx.http.clone());
        if first_ready && let Err(e) = Command::set_global_commands(&ctx.http, commands()).await {
            error!("{}: couldn't register commands: {e}", bot.name);
        }
    }

    async fn guild_create(&self, _: Context, guild: serenity::all::Guild, _: Option<bool>) {
        let is_bot = |user| guild.members.get(user).is_some_and(|m| m.user.bot);
        let voice: HashMap<_, _> = guild
            .voice_states
            .iter()
            .filter_map(|(user, v)| Some((*user, (v.channel_id?, is_bot(user)))))
            .collect();
        let mine = self
            .0
            .user
            .get()
            .and_then(|me| voice.get(me).map(|&(c, _)| c));
        self.0
            .guilds
            .lock()
            .unwrap()
            .entry(guild.id)
            .or_default()
            .voice = voice;
        self.0
            .settings
            .control
            .lock()
            .unwrap()
            .bot_voice_changed(guild.id, &self.0.name, mine);
    }

    async fn guild_delete(
        &self,
        _: Context,
        guild: UnavailableGuild,
        _: Option<serenity::all::Guild>,
    ) {
        if !guild.unavailable {
            self.0.guilds.lock().unwrap().remove(&guild.id);
            self.0
                .settings
                .control
                .lock()
                .unwrap()
                .guild_deleted(guild.id, &self.0.name);
        }
    }

    async fn voice_state_update(&self, _: Context, _: Option<VoiceState>, new: VoiceState) {
        let bot = &self.0;
        let Some(guild) = new.guild_id else { return };
        let is_bot = new.member.as_ref().is_some_and(|m| m.user.bot);
        let is_me = bot.user.get() == Some(&new.user_id);
        let gone = bot.with_guild(guild, |g| {
            match new.channel_id {
                Some(channel) => g.voice.insert(new.user_id, (channel, is_bot)),
                None => g.voice.remove(&new.user_id),
            };
            Some(new.channel_id.is_none() && is_me)
        });
        {
            let mut control = bot.settings.control.lock().unwrap();
            if is_me {
                control.bot_voice_changed(guild, &bot.name, new.channel_id);
            } else {
                control.user_voice_changed(guild, &bot.name, new.user_id, new.channel_id);
            }
        }
        // kicked from voice: drop the queue too
        if gone == Some(true) && bot.songbird.get(guild).is_some() {
            bot.leave(guild).await;
        } else {
            bot.refresh(guild);
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        match interaction {
            Interaction::Command(cmd) => {
                let Some(guild) = cmd.guild_id else { return };
                let name = cmd.data.name.clone();
                let args: Vec<String> = cmd
                    .data
                    .options
                    .iter()
                    .filter_map(|o| match &o.value {
                        CommandDataOptionValue::String(s) => Some(s.clone()),
                        CommandDataOptionValue::Integer(i) => Some(i.to_string()),
                        _ => None,
                    })
                    .collect();
                let args = args.join(" ");
                let request = Request {
                    guild,
                    channel: cmd.channel_id,
                    user: cmd.user.id,
                    roles: cmd
                        .member
                        .as_ref()
                        .map(|m| m.roles.clone())
                        .unwrap_or_default(),
                    args,
                };
                let reply = Reply::Slash {
                    http: ctx.http.clone(),
                    cmd: Box::new(cmd),
                    sent: false,
                };
                self.0.answer(&ctx, &name, request, reply).await;
            }
            Interaction::Component(component) => {
                self.0.handle_component(&ctx, component).await;
            }
            _ => {}
        }
    }

    async fn message(&self, ctx: Context, msg: Message) {
        let bot = &self.0;
        let (Some(guild), false) = (msg.guild_id, msg.author.bot) else {
            return;
        };
        // case-insensitive, since phones like to capitalize "T.p"
        let n = bot.prefix.len();
        if n == 0
            || !msg
                .content
                .get(..n)
                .is_some_and(|p| p.eq_ignore_ascii_case(&bot.prefix))
        {
            return;
        }
        let rest = msg.content[n..].trim_start();
        let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let name = name.to_lowercase();
        let name = ALIASES
            .iter()
            .find(|(alias, _)| *alias == name)
            .map_or(name.as_str(), |(_, n)| n)
            .to_string();
        let request = Request {
            guild,
            channel: msg.channel_id,
            user: msg.author.id,
            roles: msg
                .member
                .as_ref()
                .map(|m| m.roles.clone())
                .unwrap_or_default(),
            args: args.trim().into(),
        };
        let reply = Reply::Text {
            http: ctx.http.clone(),
            channel: msg.channel_id,
            to: msg.id,
            sent: None,
        };
        bot.answer(&ctx, &name, request, reply).await;
    }
}

/// A command's answer. A slash command shows a private one only to whoever used it: mistakes,
/// refusals, and looking at things, which change nothing for anyone else.
enum Said {
    Public(String),
    Private(String),
    Temporary(String, Duration),
    Queue(Box<CreateEmbed>, Option<CreateActionRow>),
}

fn private(text: impl Into<String>) -> Said {
    Said::Private(text.into())
}

impl From<String> for Said {
    fn from(text: String) -> Said {
        Said::Public(text)
    }
}

impl From<&str> for Said {
    fn from(text: &str) -> Said {
        Said::Public(text.into())
    }
}

/// Where a command's answer goes: a reply to its message, or the slash command's response.
enum Reply {
    Text {
        http: Arc<Http>,
        channel: ChannelId,
        to: MessageId,
        sent: Option<MessageId>,
    },
    Slash {
        http: Arc<Http>,
        cmd: Box<CommandInteraction>,
        sent: bool,
    },
}

impl Reply {
    /// Shows that a slow command is working: its status for a text command, and Discord's own
    /// "thinking..." for a slash command, whose status isn't shown since text would end that.
    #[allow(clippy::result_large_err)] // serenity's error type
    async fn working(&mut self, status: String) -> serenity::Result<()> {
        match self {
            Reply::Slash { http, cmd, sent } => {
                cmd.defer(&**http).await?;
                *sent = true;
                Ok(())
            }
            Reply::Text { .. } => self.show(status.into()).await,
        }
    }

    /// Sends the answer, or changes it once it's sent. Text replies are always public.
    #[allow(clippy::result_large_err)] // serenity's error type
    async fn show(&mut self, said: Said) -> serenity::Result<()> {
        let none = CreateAllowedMentions::new;
        let (text, embed, row, private, delete_after) = match said {
            Said::Public(text) => (Some(text), None, None, false, None),
            Said::Private(text) => (Some(text), None, None, true, None),
            Said::Temporary(text, duration) => (Some(text), None, None, true, Some(duration)),
            Said::Queue(embed, row) => (None, Some(*embed), row, true, None),
        };
        let has_buttons = row.is_some();
        let rows: Vec<_> = row.into_iter().collect();
        match self {
            Reply::Text {
                http,
                channel,
                to,
                sent,
            } => {
                let message_id = match *sent {
                    Some(message) => {
                        let edit = EditMessage::new()
                            .content(text.unwrap_or_default())
                            .allowed_mentions(none());
                        channel.edit_message(&**http, message, edit).await?;
                        message
                    }
                    None => {
                        let mut reply = CreateMessage::new()
                            .reference_message((*channel, *to))
                            .allowed_mentions(none());
                        if let Some(t) = text {
                            reply = reply.content(t);
                        }
                        if let Some(e) = embed {
                            reply = reply.embed(e).components(rows);
                        }
                        let message_id = channel.send_message(&**http, reply).await?.id;
                        *sent = Some(message_id);
                        message_id
                    }
                };
                if has_buttons || delete_after.is_some() {
                    let (http, channel) = (http.clone(), *channel);
                    tokio::spawn(async move {
                        tokio::time::sleep(delete_after.unwrap_or(Duration::from_secs(120))).await;
                        if delete_after.is_some() {
                            let _ = channel.delete_message(&http, message_id).await;
                        } else {
                            let _ = channel
                                .edit_message(
                                    &http,
                                    message_id,
                                    EditMessage::new().components(vec![]),
                                )
                                .await;
                        }
                    });
                }
                Ok(())
            }
            // "thinking..." was public, so a private answer takes its place
            Reply::Slash {
                http,
                cmd,
                sent: true,
            } if private => {
                cmd.delete_response(&**http).await?;
                let message = CreateInteractionResponseFollowup::new()
                    .ephemeral(true)
                    .allowed_mentions(none())
                    .content(text.unwrap_or_default());
                cmd.create_followup(&**http, message).await.map(drop)
            }
            Reply::Slash {
                http,
                cmd,
                sent: true,
            } => {
                let edit = EditInteractionResponse::new()
                    .content(text.unwrap_or_default())
                    .allowed_mentions(none());
                cmd.edit_response(&**http, edit).await.map(drop)
            }
            Reply::Slash { http, cmd, sent } => {
                let mut message = CreateInteractionResponseMessage::new()
                    .ephemeral(private)
                    .allowed_mentions(none());
                if let Some(t) = text {
                    message = message.content(t);
                }
                if let Some(e) = embed {
                    message = message.embed(e).components(rows);
                }
                cmd.create_response(&**http, CreateInteractionResponse::Message(message))
                    .await?;
                *sent = true;
                Ok(())
            }
        }
    }
}

impl Bot {
    /// Runs a command and answers it. A slow one answers at once: a text command with what it's
    /// doing, changed as it goes, and a slash command with Discord's "thinking...".
    async fn answer(self: &Arc<Self>, ctx: &Context, name: &str, req: Request, mut reply: Reply) {
        if !COMMAND_NAMES.iter().any(|c| c == name) {
            return;
        }
        if let Err(why) = self.allowed(name, &req) {
            debug!(
                "{}: command {name} not allowed for {}: {why}",
                self.name, req.user
            );
            if let Err(e) = reply.show(private(why)).await {
                error!("{}: answering {name}: {e}", self.name);
            }
            return;
        }
        let first = first_status(name, &req.args).or_else(|| {
            (name == "skip" && self.skip_needs_lookup(req.guild)).then(|| "Skipping...".into())
        });
        let (status, mut changes) = watch::channel(first.clone().unwrap_or_default());
        let text = matches!(reply, Reply::Text { .. });
        if let Some(first) = first
            && let Err(e) = reply.working(first).await
        {
            error!("{}: answering {name}: {e}", self.name);
        }
        let work = self.run(ctx, name, req, &status);
        tokio::pin!(work);
        let said = loop {
            tokio::select! {
                said = &mut work => break said,
                Ok(()) = changes.changed(), if text => {
                    let now = changes.borrow_and_update().clone();
                    if let Err(e) = reply.show(now.into()).await {
                        warn!("{}: updating the answer to {name}: {e}", self.name);
                    }
                }
            }
        };
        if let Some(said) = said
            && let Err(e) = reply.show(said).await
        {
            error!("{}: answering {name}: {e}", self.name);
        }
    }

    /// The reply to a command, or None if there's no such command.
    async fn run(
        self: &Arc<Self>,
        ctx: &Context,
        name: &str,
        req: Request,
        status: &watch::Sender<String>,
    ) -> Option<Said> {
        debug!(
            "{}: running command {name} (args: {:?}) for {}",
            self.name, req.args, req.user
        );
        Some(match name {
            "play" => self.play(req, status).await,
            "skip" => self.skip(req.guild).await,
            "prev" => self.prev(req.guild, "Back to").await,
            "replay" => self.replay(req.guild).await,
            "clear" => self.clear(req.guild),
            "eq" => self.eq(req).await,
            "help" => self.help(ctx, &req).await,
            "queue" => self.queue(req.guild).await,
            "nowplaying" => private(
                self.now_playing(req.guild)
                    .await
                    .unwrap_or_else(|| "Nothing is playing.".into()),
            ),
            "pause" => self.pause(req.guild, true),
            "resume" => self.pause(req.guild, false),
            "stop" => match self.stop(req.guild) {
                true => "Stopped and cleared the queue.".into(),
                false => private("Nothing is playing."),
            },
            "remove" => self.remove(req),
            "shuffle" => self.shuffle(req.guild),
            "loop" => self.set_loop(req),
            "seek" => self.seek(req).await,
            "volume" => self.volume(req),
            "disconnect" => {
                self.leave(req.guild).await;
                "Bye!".into()
            }
            "ping" => private(self.ping(ctx).await),
            _ => return None,
        })
    }

    fn is_dj(&self, req: &Request) -> bool {
        req.roles.iter().any(|r| self.settings.dj_roles.contains(r))
    }

    async fn play(self: &Arc<Self>, req: Request, status: &watch::Sender<String>) -> Said {
        if req.args.is_empty() {
            return private("Play what? Give me a link or something to search for.");
        }
        let is_dj = self.is_dj(&req);
        let Some((channel, mine, busy, idle)) = self.with_guild(req.guild, |g| {
            let channel = g.channel_of(req.user)?;
            let mine = self.user.get().and_then(|&me| g.channel_of(me));
            // busy: playing to people in another channel
            let busy = mine
                .filter(|&c| c != channel)
                .filter(|&c| (g.current.is_some() || g.loading) && g.listeners(c) > 0);
            Some((channel, mine, busy, g.current.is_none() && !g.loading))
        }) else {
            return private("Join a voice channel first.");
        };
        let guard = if mine != Some(channel) {
            let reserved = self
                .settings
                .control
                .lock()
                .unwrap()
                .begin_join(req.guild, &self.name, channel, req.user, busy, is_dj);
            match reserved {
                Ok(token) => token.map(|t| JoinGuard {
                    settings: self.settings.clone(),
                    guild: req.guild,
                    bot: self.name.clone(),
                    token: Some(t),
                }),
                Err(why) => return private(why),
            }
        } else {
            None
        };
        let set = |text: &'static str| {
            status.send_replace(text.into());
        };
        let finder = &self.settings.finder;
        // joins while looking up, and when nothing plays, the first track's audio too
        let lookup = async {
            let mut found = source::find(finder, &req.args).await?;
            let single = found.playlist.is_none();
            if let Some(first) = found.tracks.first_mut() {
                if idle {
                    let ready = first.prepare(finder, &set).await;
                    if single {
                        ready?;
                    }
                } else if single {
                    // queued: its YouTube page now, for the reply's link, and so a track that
                    // isn't there is said now rather than when its turn comes
                    first.locate(finder, &set).await?;
                }
            }
            Ok::<_, String>(found)
        };
        let (joined, found) = tokio::join!(self.join(req.guild, channel), lookup);
        let Found {
            playlist,
            mut tracks,
        } = match found {
            Ok(found) => found,
            Err(e) => {
                // came in just for this
                let unused = self
                    .with_guild(req.guild, |g| {
                        Some(g.current.is_none() && g.queue.is_empty() && !g.loading)
                    })
                    .unwrap_or(true);
                if joined.is_ok() && mine != Some(channel) && unused {
                    self.leave(req.guild).await;
                }
                return private(format!("Couldn't play that: {e}"));
            }
        };
        for track in &mut tracks {
            track.requester = Some(req.user);
        }
        let single = playlist.is_none();
        let total = tracks.len();
        let first = describe(&tracks[0]);
        if let Err(e) = joined {
            warn!("{}: joining voice: {e}", self.name);
            return private("Couldn't join your voice channel.");
        }
        // disconnected or moved while the lookup was running
        let still_in = match self.songbird.get(req.guild) {
            Some(call) => call.lock().await.current_channel() == Some(channel.into()),
            None => false,
        };
        if !still_in {
            return private("Couldn't play that.");
        }
        self.with_guild(req.guild, |g| {
            if let Some(&me) = self.user.get() {
                g.voice.insert(me, (channel, true));
            }
            g.announce_in = Some(req.channel);
            Some(())
        });
        if let Some(guard) = guard {
            guard.finish(channel, req.user, is_dj);
        } else {
            self.settings.control.lock().unwrap().bot_voice_changed(
                req.guild,
                &self.name,
                Some(channel),
            );
        }
        if idle {
            set("Starting...");
        }
        let (place, added) = self.enqueue(req.guild, tracks).await;
        if added == 0 {
            return private(format!("The queue is full, {} tracks.", player::QUEUE_MAX));
        }
        let what = match playlist {
            Some(ref pl) if added < total => {
                format!(
                    "{added} of {total} tracks from {} (the queue is full)",
                    playlist_link(pl)
                )
            }
            Some(ref pl) => format!("{total} tracks from {}", playlist_link(pl)),
            None => first,
        };
        match place {
            0 => {
                // answered once the audio is going
                let Some(handle) =
                    self.with_guild(req.guild, |g| Some(g.current.as_ref()?.handle.clone()))
                else {
                    return private("Couldn't play that.");
                };
                let _ = tokio::time::timeout(Duration::from_secs(15), handle.make_playable_async())
                    .await;
                // what started, now that a Spotify track has its YouTube page
                let now = self
                    .with_guild(req.guild, |g| Some(describe(&g.current.as_ref()?.track)))
                    .filter(|_| single);
                format!("Playing {}", now.unwrap_or(what)).into()
            }
            n => format!("Queued {what}, #{n} in line").into(),
        }
    }

    /// Joins a voice channel unless already there.
    async fn join(
        &self,
        guild: GuildId,
        channel: ChannelId,
    ) -> Result<(), songbird::error::JoinError> {
        if let Some(call) = self.songbird.get(guild)
            && call.lock().await.current_channel() == Some(channel.into())
        {
            return Ok(());
        }
        debug!(
            "{}: joining voice channel {channel} in guild {guild}",
            self.name
        );
        let call = self.songbird.join(guild, channel).await?;
        let mut call = call.lock().await;
        call.set_bitrate(Bitrate::Bits(REENCODE_BITRATE));
        // nobody's listening to what others say, so don't make Discord send it
        call.deafen(true).await
    }

    fn skip_needs_lookup(&self, guild: GuildId) -> bool {
        let finder = &self.settings.finder;
        self.with_guild(guild, |g| {
            g.current.as_ref()?;
            let next = g.queue.front()?;
            Some(!next.ready() || next.on_spotify(finder) || g.eq != Preset::Off)
        })
        .unwrap_or(false)
    }

    async fn skip(self: &Arc<Self>, guild: GuildId) -> Said {
        let skipped = self.with_guild(guild, |g| {
            if g.loading {
                return Some(Err("Still loading a track, try again in a moment."));
            }
            // taken first, so its End event finds nothing to move on from
            let Current {
                mut track, handle, ..
            } = g.current.take()?;
            let _ = handle.stop();
            let what = describe(&track);
            track.retried = false;
            match g.looping {
                Loop::Queue => {
                    g.remember(track.clone());
                    g.queue.push_back(track);
                }
                _ => g.remember(track),
            }
            let advance = !g.queue.is_empty();
            if advance {
                g.loading = true;
            }
            let old_announcement = g.announcement.take();
            Some(Ok((what, advance, old_announcement)))
        });
        let (what, advance, old_announcement) = match skipped {
            Some(Ok(v)) => v,
            Some(Err(why)) => return private(why),
            None => return private("Nothing is playing."),
        };
        if let Some((channel, message)) = old_announcement
            && let Some(http) = self.http.get().cloned()
        {
            tokio::spawn(async move {
                let _ = channel.delete_message(&http, message).await;
            });
        }
        if !advance {
            self.refresh(guild);
            return format!("Skipped {what}").into();
        }
        self.play_next(guild, false).await;
        let next = self.with_guild(guild, |g| Some(describe(&g.current.as_ref()?.track)));
        match next {
            Some(next) => format!("Skipped {what}\nNow playing {next}").into(),
            None => format!("Skipped {what}").into(),
        }
    }

    async fn position(&self, guild: GuildId, handle: &TrackHandle) -> Duration {
        let reported = handle
            .get_info()
            .await
            .map(|info| info.position)
            .unwrap_or_default();
        self.with_guild(guild, |g| Some(g.current.as_ref()?.position(reported)))
            .unwrap_or(reported)
    }

    fn reset_position(&self, guild: GuildId, handle: &TrackHandle, at: Duration) {
        self.with_guild(guild, |g| {
            let c = g
                .current
                .as_mut()
                .filter(|c| c.handle.uuid() == handle.uuid())?;
            c.at = at;
            c.started = Instant::now();
            Some(())
        });
    }

    async fn now_playing(&self, guild: GuildId) -> Option<String> {
        let (handle, title, length, paused) = self.with_guild(guild, |g| {
            let c = g.current.as_ref()?;
            Some((c.handle.clone(), link(&c.track), c.track.length(), c.paused))
        })?;
        let position = clock(self.position(guild, &handle).await);
        let length = length
            .map(|d| format!(" / {}", clock(d)))
            .unwrap_or_default();
        let state = if paused { "Paused at" } else { "Now playing" };
        Some(format!("{state} {title} ({position}{length})"))
    }

    async fn queue_embed(
        &self,
        guild: GuildId,
        page: usize,
    ) -> Option<(CreateEmbed, Option<CreateActionRow>)> {
        let mut desc = self.now_playing(guild).await?;
        let (total, page, pages, tracks) = self.with_guild(guild, |g| {
            match g.looping {
                Loop::Track => desc.push_str(", looping it"),
                Loop::Queue => desc.push_str(", looping the queue"),
                Loop::Off => {}
            }
            let total = g.queue.len();
            let pages = total.div_ceil(10).max(1);
            let page = page.clamp(1, pages);
            let start = (page - 1) * 10;
            let list = g
                .queue
                .iter()
                .skip(start)
                .take(10)
                .enumerate()
                .map(|(i, t)| format!("{}. {}", start + i + 1, describe(t)))
                .collect::<Vec<_>>();
            Some((total, page, pages, list))
        })?;
        if tracks.is_empty() {
            desc.push_str("\n\nNothing up next.");
        } else {
            desc.push_str("\n\n");
            desc.push_str(&tracks.join("\n"));
        }
        let embed =
            CreateEmbed::new()
                .title("Queue")
                .description(desc)
                .footer(CreateEmbedFooter::new(format!(
                    "Page {page} of {pages} • {total} tracks"
                )));
        let row = (pages > 1).then(|| {
            CreateActionRow::Buttons(vec![
                CreateButton::new(format!("queue:{guild}:{}", page.saturating_sub(1)))
                    .label("◀")
                    .style(ButtonStyle::Secondary)
                    .disabled(page <= 1),
                CreateButton::new(format!("queue:{guild}:{}", page + 1))
                    .label("▶")
                    .style(ButtonStyle::Secondary)
                    .disabled(page >= pages),
            ])
        });
        Some((embed, row))
    }

    async fn queue(&self, guild: GuildId) -> Said {
        match self.queue_embed(guild, 1).await {
            Some((embed, row)) => Said::Queue(Box::new(embed), row),
            None => private("Nothing is playing."),
        }
    }

    async fn handle_component(&self, ctx: &Context, comp: ComponentInteraction) {
        let Some((guild, page)) = comp
            .data
            .custom_id
            .strip_prefix("queue:")
            .and_then(|s| s.split_once(':'))
        else {
            return;
        };
        let (Ok(guild), Ok(page)) = (guild.parse().map(GuildId::new), page.parse()) else {
            return;
        };
        if comp.guild_id != Some(guild) {
            return;
        }
        let resp = match self.queue_embed(guild, page).await {
            Some((embed, row)) => CreateInteractionResponseMessage::new()
                .embed(embed)
                .components(row.into_iter().collect()),
            None => CreateInteractionResponseMessage::new()
                .content("Nothing is playing.")
                .embeds(vec![])
                .components(vec![]),
        };
        let _ = comp
            .create_response(&ctx.http, CreateInteractionResponse::UpdateMessage(resp))
            .await;
    }

    fn pause(self: &Arc<Self>, guild: GuildId, pause: bool) -> Said {
        let changed = self.with_guild(guild, |g| {
            let current = g.current.as_mut()?;
            if current.paused == pause {
                return Some(false);
            }
            let _ = if pause {
                current.handle.pause()
            } else {
                current.handle.play()
            };
            current.paused = pause;
            Some(true)
        });
        self.refresh(guild);
        match (changed, pause) {
            (None, _) => private("Nothing is playing."),
            (Some(true), true) => "Paused.".into(),
            (Some(true), false) => "Resumed.".into(),
            (Some(false), true) => private("Already paused."),
            (Some(false), false) => private("Not paused."),
        }
    }

    fn remove(&self, req: Request) -> Said {
        let Ok(n) = req.args.parse::<usize>() else {
            return private("Remove which? Give its number from the queue.");
        };
        let removed = self.with_guild(req.guild, |g| g.queue.remove(n.checked_sub(1)?));
        removed.map_or(private(format!("There's no #{n} in the queue.")), |track| {
            format!("Removed {}", describe(&track)).into()
        })
    }

    fn shuffle(&self, guild: GuildId) -> Said {
        let n = self.with_guild(guild, |g| {
            player::shuffle(&mut g.queue);
            Some(g.queue.len())
        });
        match n.unwrap_or(0) {
            0 | 1 => private("Nothing to shuffle."),
            n => format!("Shuffled {n} tracks.").into(),
        }
    }

    fn set_loop(&self, req: Request) -> Said {
        let wanted = match req.args.to_lowercase().as_str() {
            "" => None,
            "off" => Some(Loop::Off),
            "track" | "this" | "song" => Some(Loop::Track),
            "queue" | "all" => Some(Loop::Queue),
            _ => return private("Loop how? Use off, track or queue."),
        };
        let mode = self.with_guild(req.guild, |g| {
            g.looping = wanted.unwrap_or(match g.looping {
                Loop::Off => Loop::Track,
                Loop::Track => Loop::Queue,
                Loop::Queue => Loop::Off,
            });
            Some((g.looping, g.current.as_ref().map(|c| describe(&c.track))))
        });
        match mode.unwrap_or((Loop::Off, None)) {
            (Loop::Off, _) => "Not looping.".into(),
            (Loop::Track, Some(what)) => format!("Looping {what}").into(),
            (Loop::Track, None) => "Looping the next track.".into(),
            (Loop::Queue, _) => "Looping the queue.".into(),
        }
    }

    async fn seek(&self, req: Request) -> Said {
        let (relative, time) = match req.args.split_at_checked(1) {
            Some(("+", rest)) => (Some(true), rest),
            Some(("-", rest)) => (Some(false), rest),
            _ => (None, req.args.as_str()),
        };
        let Some(time) = source::parse_clock(time) else {
            return private("Jump where? Like 1:30, 90, +30 or -10.");
        };
        let Some((handle, length)) = self.with_guild(req.guild, |g| {
            let c = g.current.as_ref()?;
            Some((c.handle.clone(), c.track.length()))
        }) else {
            return private("Nothing is playing.");
        };
        let to = match relative {
            None => time,
            Some(forward) => {
                let now = self.position(req.guild, &handle).await;
                // `+` panics on overflow, which aborts every bot
                if forward {
                    now.saturating_add(time)
                } else {
                    now.saturating_sub(time)
                }
            }
        };
        if let Some(length) = length.filter(|&length| to > length) {
            return private(format!("It's only {} long.", clock(length)));
        }
        match handle.seek(to).result_async().await {
            Ok(at) => {
                self.reset_position(req.guild, &handle, at);
                format!("Jumped to {}.", clock(at)).into()
            }
            Err(e) => {
                warn!("{}: seek to {} failed: {e}", self.name, clock(to));
                let why = if e.to_string().contains("end of stream") {
                    "this stream doesn't support seeking there."
                } else {
                    "the track couldn't be seeked."
                };
                private(format!("Couldn't jump there: {why}"))
            }
        }
    }

    fn volume(&self, req: Request) -> Said {
        let Ok(percent) = req.args.parse::<u16>() else {
            let volume = self
                .with_guild(req.guild, |g| Some(g.volume))
                .unwrap_or(1.0);
            return private(format!("Volume {}%", (volume * 100.0).round()));
        };
        let volume = f32::from(percent.min(200)) / 100.0;
        self.with_guild(req.guild, |g| {
            g.volume = volume;
            let _ = g.current.as_ref()?.handle.set_volume(volume);
            Some(())
        });
        format!("Volume {}%", percent.min(200)).into()
    }

    /// Playback is controlled by the summoner while they're in voice, or anyone in voice if they
    /// left, and by DJs regardless. Non-DJs can only control one bot at a time. Everyone can still
    /// play, look, and skip or remove their own tracks.
    fn allowed(&self, name: &str, req: &Request) -> Result<(), String> {
        if OPEN.contains(&name)
            || ((name == "eq" || name == "volume") && req.args.is_empty())
            || self.is_dj(req)
        {
            return Ok(());
        }
        let guilds = self.guilds.lock().unwrap();
        let Some(g) = guilds.get(&req.guild) else {
            return Ok(());
        };
        let mine = |t: &source::Track| t.requester == Some(req.user);
        let own = match name {
            "skip" => g.current.as_ref().is_some_and(|c| mine(&c.track)),
            "remove" => req
                .args
                .parse::<usize>()
                .ok()
                .and_then(|n| g.queue.get(n.checked_sub(1)?))
                .is_some_and(mine),
            _ => false,
        };
        if own {
            return Ok(());
        }
        self.settings
            .control
            .lock()
            .unwrap()
            .authorize(req.guild, &self.name, req.user, |u| g.channel_of(u))
    }

    /// Starts the current track over, or plays the last one again when nothing is playing.
    async fn replay(self: &Arc<Self>, guild: GuildId) -> Said {
        let current = self.with_guild(guild, |g| {
            let current = g.current.as_mut()?;
            if current.paused {
                let _ = current.handle.play();
                current.paused = false;
            }
            Some((current.handle.clone(), describe(&current.track)))
        });
        let Some((handle, what)) = current else {
            return self.prev(guild, "Replaying").await;
        };
        self.refresh(guild);
        match handle.seek(Duration::ZERO).result_async().await {
            Ok(_) => {
                self.reset_position(guild, &handle, Duration::ZERO);
                format!("Replaying {what}").into()
            }
            Err(e) => {
                warn!("{}: replay failed: {e}", self.name);
                private("Couldn't start it over: this stream doesn't support seeking back.")
            }
        }
    }

    /// Plays the last track again; the current one goes back to the front of the queue.
    async fn prev(self: &Arc<Self>, guild: GuildId, done: &str) -> Said {
        if self.songbird.get(guild).is_none() {
            return private("I'm not in a voice channel.");
        }
        let back = self.with_guild(guild, |g| {
            if g.loading {
                return Some(Err("Still loading a track, try again in a moment."));
            }
            let Some(mut track) = g.history.pop_back() else {
                return Some(Err("Nothing played before this."));
            };
            // taken first, so its End event finds nothing to move on from
            if let Some(current) = g.current.take() {
                let _ = current.handle.stop();
                g.queue.push_front(current.track);
            }
            track.resume_at = None;
            let what = describe(&track);
            g.queue.push_front(track);
            g.loading = true;
            Some(Ok(what))
        });
        match back {
            Some(Ok(what)) => {
                self.play_next(guild, false).await;
                format!("{done} {what}").into()
            }
            Some(Err(why)) => private(why),
            None => private("Nothing played before this."),
        }
    }

    fn clear(&self, guild: GuildId) -> Said {
        let cleared = self.with_guild(guild, |g| Some(g.queue.drain(..).count()));
        match cleared.unwrap_or(0) {
            0 => private("The queue is already empty."),
            1 => "Cleared 1 track.".into(),
            n => format!("Cleared {n} tracks.").into(),
        }
    }

    async fn eq(self: &Arc<Self>, req: Request) -> Said {
        let usage = format!(
            "Presets: {}. Or your own, in dB from -{limit} to {limit} for bass, low, mid, high and treble, like `eq 6 2 0 -1 3`.",
            Preset::ALL.map(Preset::name).join(", "),
            limit = eq::BAND_LIMIT,
        );
        let now = self
            .with_guild(req.guild, |g| Some(g.eq))
            .unwrap_or(Preset::Off);
        if req.args.is_empty() {
            return private(format!("EQ {}. {usage}", now.describe()));
        }
        let Some(preset) = Preset::parse(&req.args) else {
            return private(format!("That's not an EQ. {usage}"));
        };
        if preset == now {
            return private(format!("EQ is already {}.", now.describe()));
        }
        self.with_guild(req.guild, |g| {
            g.eq = preset;
            Some(())
        });
        self.restart(req.guild).await;
        format!("EQ {}.", preset.describe()).into()
    }

    async fn help(&self, ctx: &Context, req: &Request) -> Said {
        let content = help(&self.prefix, !self.settings.dj_roles.is_empty());
        let message = CreateMessage::new()
            .content(content)
            .allowed_mentions(CreateAllowedMentions::new());
        match req.user.dm(&ctx.http, message).await {
            Ok(_) => Said::Temporary("📬 Sent to your DMs.".into(), Duration::from_secs(5)),
            Err(e) => {
                warn!("{}: couldn't DM help to {}: {e}", self.name, req.user);
                private("❌ I couldn't DM you. Enable DMs from server members.")
            }
        }
    }

    /// Posts "Now playing" where play was last used, in place of the previous announcement.
    pub fn announce(self: &Arc<Self>, guild: GuildId) {
        let Some(http) = self.http.get().cloned() else {
            return;
        };
        let Some((channel, old, text)) = self.with_guild(guild, |g| {
            let text = format!("Now playing {}", describe(&g.current.as_ref()?.track));
            Some((g.announce_in?, g.announcement.take(), text))
        }) else {
            return;
        };
        let bot = self.clone();
        tokio::spawn(async move {
            if let Some((channel, message)) = old {
                let _ = channel.delete_message(&http, message).await;
            }
            let message = CreateMessage::new()
                .content(text)
                .allowed_mentions(CreateAllowedMentions::new());
            match channel.send_message(&http, message).await {
                Ok(sent) => {
                    bot.with_guild(guild, |g| g.announcement.replace((channel, sent.id)));
                }
                Err(e) => warn!("{}: announcing a track: {e}", bot.name),
            }
        });
    }

    /// Says where play was last used that a track was dropped when its turn came, and how many
    /// other queued tracks went with it.
    pub fn dropped(
        self: &Arc<Self>,
        guild: GuildId,
        track: &source::Track,
        why: &str,
        cleared: usize,
    ) {
        let Some(http) = self.http.get().cloned() else {
            return;
        };
        let Some(channel) = self.with_guild(guild, |g| g.announce_in) else {
            return;
        };
        let mut text = format!("Couldn't play {}: {why}", describe(track));
        match cleared {
            0 => {}
            1 => text.push_str(". Cleared the queue's other YouTube track too."),
            n => drop(write!(
                text,
                ". Cleared the queue's {n} other YouTube tracks too."
            )),
        }
        let message = CreateMessage::new()
            .content(text)
            .allowed_mentions(CreateAllowedMentions::new());
        let bot = self.clone();
        tokio::spawn(async move {
            if let Err(e) = channel.send_message(&http, message).await {
                warn!("{}: telling about a dropped track: {e}", bot.name);
            }
        });
    }

    /// Gateway heartbeat latency, unknown until the first heartbeat.
    async fn ping(&self, ctx: &Context) -> String {
        let Some(shards) = self.shards.get() else {
            return "🏓 Pong!".into();
        };
        match shards
            .runners
            .lock()
            .await
            .get(&ctx.shard_id)
            .and_then(|r| r.latency)
        {
            Some(latency) => format!("🏓 Pong! Latency: **{}ms**", latency.as_millis()),
            None => "🏓 Pong!".into(),
        }
    }
}

/// Every command, from the slash command definitions.
fn help(prefix: &str, dj: bool) -> String {
    let mut text = match prefix {
        "" => "Commands, as slash commands:".to_string(),
        prefix => format!("Commands, as slash commands or text like `{prefix}play`:"),
    };
    for command in commands() {
        let json = serde_json::to_value(&command).unwrap_or_default();
        let name = json["name"].as_str().unwrap_or_default();
        let mut usage = name.to_string();
        for option in json["options"].as_array().into_iter().flatten() {
            let arg = option["name"].as_str().unwrap_or_default();
            let _ = match option["required"].as_bool() {
                Some(true) => write!(usage, " <{arg}>"),
                _ => write!(usage, " [{arg}]"),
            };
        }
        let aliases: Vec<String> = ALIASES
            .iter()
            .filter(|(_, n)| *n == name)
            .map(|(a, _)| format!("`{a}`"))
            .collect();
        let aliases = match aliases.is_empty() {
            true => String::new(),
            false => format!(" ({})", aliases.join(", ")),
        };
        let description = json["description"].as_str().unwrap_or_default();
        let _ = write!(text, "\n`{usage}`{aliases}: {description}");
    }
    if dj {
        text.push_str("\nOnly DJs, and whoever brought me in while they're in my channel, can control playback. Only DJs can bring another bot into an occupied channel or control more than one bot at a time. Everyone can play, see the queue, and skip or remove their own tracks.");
    } else {
        text.push_str("\nWhoever brought me in while they're in my channel can control playback. Only one bot can be in a channel, and you can only control one bot at a time. Everyone can play, see the queue, and skip or remove their own tracks.");
    }
    text
}

/// What a slow command shows while it works, or None for one that answers right away.
fn first_status(name: &str, args: &str) -> Option<String> {
    let text = match name {
        "play" if args.is_empty() => return None,
        "play" if args.contains("spotify.com/") || args.starts_with("spotify:") => {
            "Reading the Spotify link..."
        }
        "play" if args.starts_with("https://") || args.starts_with("http://") => {
            "Looking up the link..."
        }
        "play" => "Searching...",
        "prev" => "Going back...",
        "replay" => "Starting over...",
        "seek" if !args.is_empty() => "Jumping...",
        "eq" if !args.is_empty() => "Setting the EQ...",
        _ => return None,
    };
    Some(text.into())
}

/// Playback is controlled by whoever brought the bot in while they're in its channel, and
/// otherwise by anyone in its channel. DJs and own-track actions are let through before this.
fn may_control(
    user: UserId,
    own_track: bool,
    bot: Option<ChannelId>,
    user_in: Option<ChannelId>,
    summoner_here: Option<UserId>,
    has_dj: bool,
) -> Result<(), String> {
    match (bot, summoner_here) {
        _ if own_track => Ok(()),
        (None, _) => Ok(()),
        (Some(bot), _) if user_in != Some(bot) => Err(format!("Join <#{bot}> to control me.")),
        (_, Some(summoner)) if summoner != user => {
            let who = match has_dj {
                true => "only they and DJs",
                false => "only they",
            };
            Err(format!(
                "<@{summoner}> brought me in, so {who} can do that while they're here."
            ))
        }
        _ => Ok(()),
    }
}

/// **Title** (3:07)
fn describe(track: &source::Track) -> String {
    let length = track
        .length()
        .map(|d| format!(" ({})", clock(d)))
        .unwrap_or_default();
    link(track) + &length
}

/// Discord shows backslash escapes in link text as typed, so whatever could break the link or
/// bold becomes a look-alike. Long titles are cut so a queue fits in one message.
fn escape_title(title: &str) -> String {
    title
        .chars()
        .take(100)
        .map(|c| match c {
            '[' => '\u{ff3b}',
            ']' => '\u{ff3d}',
            '*' => '\u{2217}',
            '\n' | '\r' => ' ',
            c => c,
        })
        .collect()
}

/// The title in bold, linked without an embed.
fn link(track: &source::Track) -> String {
    format!("**[{}](<{}>)**", escape_title(&track.title), track.page())
}

/// The playlist title in bold, linked without an embed, followed by its kind (e.g. YouTube playlist).
fn playlist_link(playlist: &source::Playlist) -> String {
    let title = escape_title(&playlist.title);
    if playlist.url.is_empty() {
        format!("**{title}** {}", playlist.kind)
    } else {
        format!("**[{title}](<{}>)** {}", playlist.url, playlist.kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dj_rules() {
        let (me, them) = (UserId::new(1), UserId::new(2));
        let (here, there) = (ChannelId::new(10), ChannelId::new(20));
        assert!(may_control(me, false, None, None, None, false).is_ok());
        assert!(may_control(me, false, Some(here), Some(here), Some(me), false).is_ok());
        // someone else brought it in and is still listening
        assert!(may_control(me, false, Some(here), Some(here), Some(them), false).is_err());
        assert!(may_control(me, false, Some(here), Some(here), Some(them), true).is_err());
        // they left, so it's up to whoever's in the channel
        assert!(may_control(me, false, Some(here), Some(here), None, false).is_ok());
        assert!(may_control(me, false, Some(here), Some(there), None, false).is_err());
        assert!(may_control(me, false, Some(here), None, Some(me), false).is_err());
        assert!(may_control(me, true, Some(here), Some(there), Some(them), false).is_ok());
    }

    #[test]
    fn multi_bot_rules() {
        let guild = GuildId::new(1);
        let (vc1, vc2) = (ChannelId::new(10), ChannelId::new(20));
        let (alice, bob, carol, dj) = (
            UserId::new(1),
            UserId::new(2),
            UserId::new(3),
            UserId::new(4),
        );
        let join = |c: &mut Control, bot: &str, vc, user, is_dj| {
            let tok = c
                .begin_join(guild, bot, vc, user, None, is_dj)
                .unwrap()
                .unwrap();
            c.finish_join(guild, bot, tok, vc, user, is_dj);
        };
        let auth = |c: &mut Control, v: &HashMap<UserId, ChannelId>, bot: &str, user| {
            c.authorize(guild, bot, user, |u| v.get(&u).copied())
        };

        let mut c = Control::new(true);

        // in-flight join blocks a concurrent non-DJ summon into the same VC; cancelling frees it
        let tok = c
            .begin_join(guild, "destiny", vc1, alice, None, false)
            .unwrap()
            .unwrap();
        assert!(c.begin_join(guild, "titan", vc1, bob, None, false).is_err());
        c.cancel_join(guild, "destiny", tok);

        // leave during lookup must not resurrect stale channel state on finish_join
        let stale = c
            .begin_join(guild, "destiny", vc1, alice, None, false)
            .unwrap()
            .unwrap();
        c.left(guild, "destiny");
        c.finish_join(guild, "destiny", stale, vc1, alice, false);
        assert!(c.begin_join(guild, "titan", vc1, bob, None, false).is_ok());
        c.left(guild, "titan");

        // Bob summons destiny in VC1; non-DJ can't bring titan in, DJ can; 3rd bot still blocked for non-DJ
        join(&mut c, "destiny", vc1, bob, false);
        assert!(
            c.begin_join(guild, "titan", vc1, alice, None, false)
                .is_err()
        );
        join(&mut c, "titan", vc1, dj, true);
        assert!(
            c.begin_join(guild, "third", vc1, alice, None, false)
                .is_err()
        );

        let mut voice = HashMap::from([(alice, vc1), (bob, vc1), (carol, vc1), (dj, vc1)]);

        // DJ leaves VC1: titan is unclaimed, but Bob controls destiny so he can't control titan or an idle bot
        voice.remove(&dj);
        c.user_voice_changed(guild, "titan", dj, None);
        assert!(auth(&mut c, &voice, "destiny", bob).is_ok());
        assert!(auth(&mut c, &voice, "titan", bob).is_err());
        assert!(auth(&mut c, &voice, "third", bob).is_err());

        // Alice (not controlling destiny) takes titan; when Bob leaves, Alice can't also control destiny
        assert!(auth(&mut c, &voice, "titan", alice).is_ok());
        voice.remove(&bob);
        c.user_voice_changed(guild, "destiny", bob, None);
        assert!(auth(&mut c, &voice, "destiny", alice).is_err());

        // Carol can control destiny, locking her out of titan; Bob returning frees Carol to control titan
        assert!(auth(&mut c, &voice, "destiny", carol).is_ok());
        assert!(auth(&mut c, &voice, "titan", carol).is_err());
        voice.insert(bob, vc1);
        assert!(auth(&mut c, &voice, "destiny", carol).is_err());
        assert!(auth(&mut c, &voice, "titan", carol).is_ok());
        voice.remove(&bob);
        assert!(auth(&mut c, &voice, "destiny", carol).is_err());

        // Leaving VC1 and rejoining releases Alice's unclaimed lock on titan
        voice.remove(&alice);
        c.user_voice_changed(guild, "titan", alice, None);
        voice.insert(alice, vc1);
        assert!(auth(&mut c, &voice, "destiny", alice).is_ok());
        assert!(auth(&mut c, &voice, "titan", alice).is_err());

        // Bob moves to VC2 and summons third: allowed and releases his summoner ownership of destiny
        voice.insert(bob, vc2);
        join(&mut c, "third", vc2, bob, false);
        voice.insert(bob, vc1);
        assert!(auth(&mut c, &voice, "destiny", alice).is_ok());

        // Disconnecting destiny lets Alice control titan again
        c.left(guild, "destiny");
        assert!(auth(&mut c, &voice, "titan", alice).is_ok());
    }

    #[test]
    fn command_lists_match() {
        for name in ALIASES.iter().map(|(_, n)| n).chain(OPEN) {
            assert!(
                COMMAND_NAMES.iter().any(|n| n == name),
                "{name} isn't a command"
            );
        }
        let help = help("t.", true);
        assert!(help.contains("`seek <time>`") && help.contains("`play <track>` (`p`)"));
        assert!(
            help.len() < 2000,
            "help is {} bytes, more than a message",
            help.len()
        );
    }
}
