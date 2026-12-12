use std::{
   cell::RefCell,
   collections::HashMap,
};

use sunbird::plugin::{
   commands::{
      Branch,
      Command,
      CommandOption,
      CommandShape,
      Invocation,
      OptionKind,
      OptionValue,
      Outcome,
      Subcommand,
      declare_command,
   },
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::{
      current_user,
      now,
   },
   http::{
      Method,
      Request,
      fetch,
   },
   json::{
      Kind,
      Value,
   },
   log::{
      Level,
      write,
   },
   storage,
   stores::{
      Cell,
      sql,
   },
   types::{
      Icon,
      Place,
   },
   ui::{
      Action,
      Choice,
      MenuAction,
      MenuTarget,
      PictureShape,
      UiError,
      add_menu_action,
      notify,
      notify_picture,
      toast,
   },
};
use sunbird_sdk::Event;

// Like Vencord's MaxCalls. Desktop has the row in the menu on a voice channel.
// Phones have no such menu, so `/maxcalls watch`, `unwatch` and `list` do the
// same everywhere. The gateway gives no old channel with a voice state, so
// where everyone is gets tracked here to tell a join from a mute.

const WATCHED_KEY: &str = "watchedChannels";
// Someone hopping in and out of a channel only notifies once per minute
const REPEAT_COOLDOWN_MS: u64 = 60_000;
const GUILD_VOICE: u16 = 2;
const GUILD_STAGE_VOICE: u16 = 13;
const WEBHOOK_HOSTS: [&str; 3] = [
   "https://discord.com/api/webhooks/",
   "https://canary.discord.com/api/webhooks/",
   "https://ptb.discord.com/api/webhooks/",
];

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "desktopNotification",
      title = "Show a notification",
      description = "On this device, when someone joins a watched voice channel",
      default = true
   )]
   notification: bool,
   #[setting(
      key = "webhookUrl",
      title = "Webhook URL",
      description = "Phone notifications: a Discord webhook URL from a private server of yours. \
                     Joins are posted there with a mention of you, which Discord's mobile app \
                     pushes to your phone",
      default = "",
      secret
   )]
   webhook_url:  String,
}

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
   Watch,
   Unwatch,
   Command,
   Voice,
   Batch,
   Passive,
   Supplemental,
   Guild,
   Channel,
}

#[derive(Clone, Copy)]
struct Call {
   channel: u64,
   guild:   Option<u64>,
}

/// One voice state of a payload.
struct Seen {
   user:   u64,
   call:   Option<Call>,
   name:   Option<String>,
   avatar: Option<String>,
}

struct Join {
   user:   u64,
   call:   Call,
   name:   Option<String>,
   avatar: Option<String>,
}

#[derive(sunbird_sdk::ToJson)]
struct Mentions {
   users: Vec<String>,
}

#[derive(sunbird_sdk::ToJson)]
struct Post {
   content:          String,
   allowed_mentions: Mentions,
}

#[derive(Default)]
struct State {
   watched:  Vec<u64>,
   /// The voice and stage channels known, with their names.
   voice:    HashMap<u64, String>,
   calls:    HashMap<u64, Call>,
   notified: HashMap<(u64, u64), u64>,
   rows:     Vec<Action>,
   command:  Option<Command>,
   hooks:    Vec<Subscription>,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::default();
}

impl State {
   fn save(&self) {
      let ids: Vec<String> = self.watched.iter().map(u64::to_string).collect();
      if let Err(err) = storage::set(WATCHED_KEY, &ids.to_json()) {
         write(
            Level::Warn,
            &format!("the watched channels were not saved: {err:?}"),
         );
      }
   }

   fn set_watched(&mut self, channel: u64, watch: bool) {
      let was = self.watched.contains(&channel);
      if watch && !was {
         self.watched.push(channel);
      } else if !watch && was {
         self.watched.retain(|&id| id != channel);
      } else {
         return;
      }
      self.save();
   }

   /// A channel nothing is known about passes, so a cache that could not be
   /// read never hides the row.
   fn may_be_voice(&self, channel: u64) -> bool {
      self.voice.is_empty() || self.voice.contains_key(&channel)
   }

   fn learn(&mut self, channel: &Value) {
      let Some(channel_id) = id(channel, "id") else {
         return;
      };
      let kind = id(channel, "type");
      if kind == Some(GUILD_VOICE.into()) || kind == Some(GUILD_STAGE_VOICE.into()) {
         self
            .voice
            .insert(channel_id, text(channel, "name").unwrap_or_default());
      }
   }

   /// Records where `seen` is now, and gives the join to tell about, if it is one.
   fn track(&mut self, seen: Seen, me: Option<u64>, at: u64, alert: bool) -> Option<Join> {
      let before = match seen.call {
         Some(call) => self.calls.insert(seen.user, call),
         None => self.calls.remove(&seen.user),
      };
      let call = seen.call?;
      if !alert
         || before.is_some_and(|before| before.channel == call.channel)
         || Some(seen.user) == me
         || !self.watched.contains(&call.channel)
      {
         return None;
      }
      let recent = |then: u64| at.saturating_sub(then) < REPEAT_COOLDOWN_MS;
      let key = (seen.user, call.channel);
      if self.notified.get(&key).is_some_and(|&then| recent(then)) {
         return None;
      }
      self.notified.retain(|_, then| recent(*then));
      self.notified.insert(key, at);
      Some(Join {
         user: seen.user,
         call,
         name: seen.name,
         avatar: seen.avatar,
      })
   }
}

fn id(json: &Value, key: &str) -> Option<u64> {
   json.get(key)?.unsigned()
}

fn text(json: &Value, key: &str) -> Option<String> {
   json.get(key)?.text().filter(|text| !text.is_empty())
}

fn items(json: &Value, key: &str) -> Vec<Value> {
   json.get(key).map(|list| list.items()).unwrap_or_default()
}

fn seen(state: &Value, user: u64, guild: Option<u64>) -> Seen {
   let member = state.get("member");
   let person = member.as_ref().and_then(|member| member.get("user"));
   let of = |from: &Option<Value>, key: &str| from.as_ref().and_then(|from| text(from, key));
   Seen {
      user,
      call: id(state, "channel_id").map(|channel| Call { channel, guild }),
      name: of(&member, "nick")
         .or_else(|| of(&person, "global_name"))
         .or_else(|| of(&person, "username")),
      avatar: of(&person, "avatar"),
   }
}

/// Reads voice states wherever a payload carries them: a bare state, a
/// `voice_states` list, a list of either, or a `guilds` list of those.
fn read(json: &Value, guild: Option<u64>, out: &mut Vec<Seen>) {
   match json.kind() {
      Kind::Array => {
         for item in json.items() {
            read(&item, guild, out);
         }
      },
      Kind::Object => {
         let guild = id(json, "guild_id").or_else(|| id(json, "id")).or(guild);
         if let Some(user) = id(json, "user_id") {
            out.push(seen(json, user, guild));
         }
         if let Some(states) = json.get("voice_states") {
            read(&states, guild, out);
         }
         if let Some(guilds) = json.get("guilds") {
            read(&guilds, None, out);
         }
      },
      _ => {},
   }
}

/// The digits a cache key ends in, which is the id it is about.
fn key_id(key: &str) -> Option<u64> {
   key.rsplit(':').next()?.parse().ok()
}

fn cell_text(cell: Option<&Cell>) -> Option<String> {
   match cell? {
      Cell::Text(text) if !text.is_empty() => Some(text.clone()),
      Cell::Integer(value) => Some(value.to_string()),
      _ => None,
   }
}

/// The first of `paths` that row `id` of the client's cache table holds.
async fn lookup(table: &str, paths: &[&str], id: u64) -> Option<String> {
   let fields = paths
      .iter()
      .map(|path| format!("json_extract(CAST(v AS TEXT), '$.{path}')"))
      .collect::<Vec<_>>()
      .join(", ");
   let rows = sql(
      format!("SELECT COALESCE({fields}, NULL) FROM {table} WHERE k LIKE ?"),
      vec![format!("%{id}")],
   )
   .await
   .ok()?;
   cell_text(rows.rows.first()?.first())
}

async fn load_voice_channels() {
   let rows = sql(
      format!(
         "SELECT k, json_extract(CAST(v AS TEXT), '$.name') FROM channels WHERE \
          json_extract(CAST(v AS TEXT), '$.type') IN ({GUILD_VOICE}, {GUILD_STAGE_VOICE})"
      ),
      Vec::new(),
   )
   .await;
   let rows = match rows {
      Ok(rows) => rows,
      Err(err) => {
         write(
            Level::Warn,
            &format!("could not read the channel list: {err}"),
         );
         return;
      },
   };
   STATE.with_borrow_mut(|state| {
      for row in &rows.rows {
         if let Some(id) = cell_text(row.first()).and_then(|key| key_id(&key)) {
            state
               .voice
               .insert(id, cell_text(row.get(1)).unwrap_or_default());
         }
      }
   });
}

fn is_webhook(url: &str) -> bool {
   let Some(rest) = WEBHOOK_HOSTS
      .iter()
      .find_map(|host| url.strip_prefix(host))
   else {
      return false;
   };
   rest.split_once('/').is_some_and(|(id, token)| {
      !id.is_empty()
         && id.chars().all(|c| c.is_ascii_digit())
         && !token.is_empty()
         && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
   })
}

async fn send_to_phone(url: &str, text: &str) {
   if url.is_empty() {
      return;
   }
   if !is_webhook(url) {
      write(
         Level::Warn,
         "the webhook URL setting is not a Discord webhook URL",
      );
      return;
   }
   let me = current_user().map(|me| me.to_string());
   let post = Post {
      content:          match &me {
         Some(me) => format!("<@{me}> {text}"),
         None => text.to_owned(),
      },
      allowed_mentions: Mentions {
         users: me.into_iter().collect(),
      },
   };
   let request = Request {
      method:  Method::Post,
      url:     url.to_owned(),
      headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
      body:    Some(post.to_json().into_bytes()),
   };
   // Includes rate limits: the notification is dropped instead of retried
   match fetch(request).await {
      Ok(response) if (200..300).contains(&response.status) => {},
      Ok(response) => {
         write(
            Level::Warn,
            &format!("the webhook rejected the notification: {}", response.status),
         );
      },
      Err(err) => {
         write(
            Level::Warn,
            &format!("the phone notification was not sent: {err:?}"),
         );
      },
   }
}

async fn announce(join: Join) {
   let options = Options::load();
   let known = STATE.with_borrow(|state| state.voice.get(&join.call.channel).cloned());
   let channel = match known.filter(|name| !name.is_empty()) {
      Some(name) => name,
      None => {
         lookup("channels", &["name"], join.call.channel)
            .await
            .unwrap_or_else(|| "a voice channel".to_owned())
      },
   };
   let name = match join.name {
      Some(name) => name,
      None => {
         lookup("users", &["global_name", "username"], join.user)
            .await
            .unwrap_or_else(|| "Someone".to_owned())
      },
   };
   let guild = match join.call.guild {
      Some(guild) => lookup("guilds", &["properties.name"], guild).await,
      None => None,
   };

   if options.notification {
      let title = format!("{name} joined {channel}");
      let body = guild.as_deref().unwrap_or("Voice channel");
      match &join.avatar {
         Some(avatar) => {
            notify_picture(
               &title,
               Some(body),
               false,
               &format!(
                  "https://cdn.discordapp.com/avatars/{}/{avatar}.png?size=64",
                  join.user
               ),
               PictureShape::Circle,
            );
         },
         None => notify(&title, Some(body), false),
      }
   }

   let place = guild.map(|guild| format!(" in {guild}")).unwrap_or_default();
   send_to_phone(
      &options.webhook_url,
      &format!("**{name}** joined **{channel}**{place}"),
   )
   .await;
}

fn menu_row(label: &str, icon: &str) -> MenuAction {
   MenuAction {
      row:         Choice {
         label:  label.to_owned(),
         icon:   Some(Icon::Mana(icon.to_owned())),
         danger: false,
      },
      priority:    0,
      conditional: true,
      children:    Vec::new(),
   }
}

fn command_shape() -> CommandShape {
   let channel = || {
      vec![CommandOption {
         name: "channel".to_owned(),
         description: "The voice channel, or the open one when left out".to_owned(),
         kind: OptionKind::Channel,
         required: false,
         channel_types: vec![GUILD_VOICE, GUILD_STAGE_VOICE],
         ..Default::default()
      }]
   };
   let leaf = |name: &str, description: &str, options| {
      Branch::Subcommand(Subcommand {
         name: name.to_owned(),
         description: description.to_owned(),
         options,
      })
   };
   CommandShape::Subcommands(vec![
      leaf(
         "watch",
         "Notify me when someone joins a voice channel",
         channel(),
      ),
      leaf(
         "unwatch",
         "Stop notifying me about a voice channel",
         channel(),
      ),
      leaf("list", "List the voice channels being watched", Vec::new()),
   ])
}

fn list(state: &State) -> String {
   if state.watched.is_empty() {
      return "No voice channels are being watched. Use `/maxcalls watch` to add one.".to_owned();
   }
   state
      .watched
      .iter()
      .map(|id| format!("<#{id}>"))
      .collect::<Vec<_>>()
      .join("\n")
}

fn change(state: &mut State, invocation: &Invocation, place: Place, watch: bool) -> String {
   let picked = invocation.arguments.iter().find_map(|argument| {
      match argument.value {
         OptionValue::Channel(id) if argument.name == "channel" => Some(id),
         _ => None,
      }
   });
   let Some(channel) = picked.or(place.channel) else {
      return "Name a voice channel, or run this inside one.".to_owned();
   };
   let was = state.watched.contains(&channel);
   if watch && !was && picked.is_none() && !state.may_be_voice(channel) {
      return "This is not a voice channel. Name one with the `channel` option.".to_owned();
   }
   state.set_watched(channel, watch);
   match (watch, was) {
      (true, true) => format!("<#{channel}> is already being watched."),
      (true, false) => format!("You will be notified when someone joins <#{channel}>."),
      (false, true) => format!("<#{channel}> is no longer being watched."),
      (false, false) => format!("<#{channel}> was not being watched."),
   }
}

struct MaxCalls;

#[sunbird_sdk::plugin(
   grants: [gateway, http],
   description: "Watch any number of voice channels without joining them, and get notified when someone joins one. Right click a voice channel or use /maxcalls to watch it.",
   version: "1.0.0",
   author: "binn",
   tags: Hook,
   settings: Options,
)]
impl Plugin for MaxCalls {
   async fn init() -> Result<(), String> {
      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      let mut hooks = vec![
         subscribe(Hook::Voice.into(), Event::VoiceStateUpdate.name(), all)
            .map_err(|err| format!("voice states are not available: {err:?}"))?,
      ];
      // The rest add other servers' joins, starting points and channel names,
      // and some builds lack them.
      for (hook, event) in [
         (Hook::Batch, Event::VoiceStateUpdateBatch.name()),
         (Hook::Passive, Event::PassiveUpdateV2.name()),
         (Hook::Supplemental, Event::ReadySupplemental.name()),
         (Hook::Guild, Event::GuildCreate.name()),
         (Hook::Channel, Event::ChannelCreate.name()),
         (Hook::Channel, Event::ChannelUpdate.name()),
      ] {
         match subscribe(hook.into(), event, all) {
            Ok(subscription) => hooks.push(subscription),
            Err(err) => write(Level::Warn, &format!("{event} is not tracked: {err:?}")),
         }
      }

      let mut rows = Vec::new();
      for (hook, label, icon) in [
         (Hook::Watch, "Notify Me When Someone Joins", "Bell"),
         (Hook::Unwatch, "Stop Notifying Me About Joins", "BellSlash"),
      ] {
         match add_menu_action(hook.into(), MenuTarget::Channel, &menu_row(label, icon)) {
            Ok(row) => rows.push(row),
            Err(UiError::NotOnThisPlatform) => {},
            Err(err) => {
               write(
                  Level::Warn,
                  &format!("the channel menu row was not added: {}", err.name()),
               );
            },
         }
      }

      let command = declare_command(
         Hook::Command.into(),
         "maxcalls",
         "Watch voice channels and get notified when someone joins",
         None,
         &command_shape(),
      )
      .inspect_err(|err| write(Level::Warn, &format!("/maxcalls was not declared: {err:?}")))
      .ok();

      let watched = storage::get(WATCHED_KEY)
         .and_then(|json| Vec::<String>::parse(&json))
         .unwrap_or_default()
         .iter()
         .filter_map(|id| id.parse().ok())
         .collect();
      STATE.with_borrow_mut(|state| {
         state.watched = watched;
         state.hooks = hooks;
         state.rows = rows;
         state.command = command;
      });
      load_voice_channels().await;
      Ok(())
   }

   async fn gateway_event(tag: Hook, payload: &Payload) {
      let json = payload.json();
      let me = current_user();
      let at = now();
      let joins = STATE.with_borrow_mut(|state| {
         let mut found = Vec::new();
         let alert = match tag {
            Hook::Voice | Hook::Batch => {
               read(&json, None, &mut found);
               true
            },
            Hook::Passive => {
               // Voice changes in servers that are not open, as deltas.
               let guild = id(&json, "guild_id");
               for voice in items(&json, "updated_voice_states") {
                  if let Some(user) = id(&voice, "user_id") {
                     found.push(seen(&voice, user, guild));
                  }
               }
               for user in items(&json, "removed_voice_states") {
                  if let Some(user) = user.unsigned()
                     && state
                        .calls
                        .get(&user)
                        .is_some_and(|call| call.guild == guild)
                  {
                     state.calls.remove(&user);
                  }
               }
               true
            },
            // Who is already in a call, which is no join.
            Hook::Supplemental => {
               read(&json, None, &mut found);
               false
            },
            Hook::Guild => {
               for channel in items(&json, "channels") {
                  state.learn(&channel);
               }
               read(&json, None, &mut found);
               false
            },
            Hook::Channel => {
               state.learn(&json);
               false
            },
            _ => false,
         };
         found
            .into_iter()
            .filter_map(|seen| state.track(seen, me, at, alert))
            .collect::<Vec<_>>()
      });
      for join in joins {
         announce(join).await;
      }
   }

   fn menu_action_visible(tag: Hook, _target: MenuTarget, id: u64) -> bool {
      STATE.with_borrow(|state| {
         let watched = state.watched.contains(&id);
         match tag {
            Hook::Watch => !watched && state.may_be_voice(id),
            Hook::Unwatch => watched,
            _ => false,
         }
      })
   }

   async fn menu_action(tag: Hook, _child: Option<u32>, _target: MenuTarget, id: u64) {
      let watch = tag == Hook::Watch;
      STATE.with_borrow_mut(|state| state.set_watched(id, watch));
      toast(if watch {
         "You will be notified when someone joins"
      } else {
         "No longer watching this channel"
      });
   }

   async fn invoked(_tag: Hook, invocation: Invocation, place: Place) -> Outcome {
      let reply = STATE.with_borrow_mut(|state| {
         match invocation.path.first().map(String::as_str) {
            Some("watch") => change(state, &invocation, place, true),
            Some("unwatch") => change(state, &invocation, place, false),
            Some("list") => list(state),
            _ => "Use `/maxcalls watch`, `/maxcalls unwatch` or `/maxcalls list`.".to_owned(),
         }
      });
      Outcome::Reply(reply)
   }
}
