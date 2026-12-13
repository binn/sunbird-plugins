use std::{
   cell::RefCell,
   collections::HashMap,
};

use exports::sunbird::plugin::{
   rewrite_handler::Verdict,
   ui_handler::Event as UiEvent,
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
   discord::get,
   discord_write::{
      Write,
      WriteMethod,
      send,
   },
   entities::MessageFlags,
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::{
      current_user,
      now,
      sleep,
   },
   json::Value,
   log::{
      Level,
      write,
   },
   rewrite::{
      enqueue,
      intercept,
      set_raw_json,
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
      Align,
      Button,
      ButtonStyle,
      Choice,
      Component,
      MenuAction,
      MenuTarget,
      Mounted,
      Node,
      Scroll,
      Space,
      Stack,
      Text,
      TextStyle,
      UiError,
      add_menu_action,
      choose,
      mount,
      open_page,
      open_url,
      toast,
   },
};
use sunbird_sdk::{
   Event,
   Slot,
};

// Like Vencord's TraceHide. Sunbird cannot filter Discord's lists, so while
// hiding is on a hidden person's DMs are stopped before Discord sees them and
// kept in an inbox here. Nothing changes on Discord's side: the messages are
// in the DM's history and load when it is opened.

const DM: u64 = 1;
const DISCORD_EPOCH: u64 = 1_420_070_400_000;
const CONTENT_LIMIT: usize = 300;
// Each close is a request to Discord, so they are not fired all at once
const PANIC_GAP_MS: u32 = 350;

const ACTIVE_KEY: &str = "active";
const ROWS_KEY: &str = "rows";

// Gateway tags
const READY: u32 = 0;
const CHANNEL_CREATED: u32 = 1;
const CHANNEL_DELETED: u32 = 2;
const VOICE: u32 = 3;
const MESSAGE: u32 = 4;
const CALL: u32 = 5;

// Menu tags
const HIDE_USER: u32 = 0;
const UNHIDE_USER: u32 = 1;
const HIDE_GUILD: u32 = 2;
const UNHIDE_GUILD: u32 = 3;

// Node tags
const INERT: u32 = 0;
const HEADER: u32 = 1;
const PAGE: u32 = 2;
const TOGGLE: u32 = 3;
const REVEAL: u32 = 4;
const MARK_READ: u32 = 5;
const CLEAR: u32 = 6;
const PANIC: u32 = 7;
/// A button of a row on the page is tagged `TAPS` plus its place in `State::taps`.
const TAPS: u32 = 100;

const EYE: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path fill="#000" d="M12 5C6.5 5 2.7 9 1.5 12c1.2 3 5 7 10.5 7s9.3-4 10.5-7C21.3 9 17.5 5 12 5Zm0 11.5A4.5 4.5 0 1 1 12 7.5a4.5 4.5 0 0 1 0 9Zm0-7a2.5 2.5 0 1 0 0 5 2.5 2.5 0 0 0 0-5Z"/></svg>"##;
const EYE_OFF: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path fill="#000" d="M12 5C6.5 5 2.7 9 1.5 12c1.2 3 5 7 10.5 7s9.3-4 10.5-7C21.3 9 17.5 5 12 5Zm0 11.5A4.5 4.5 0 1 1 12 7.5a4.5 4.5 0 0 1 0 9Zm0-7a2.5 2.5 0 1 0 0 5 2.5 2.5 0 0 0 0-5Z"/><path fill="none" stroke="#000" stroke-width="2.2" stroke-linecap="round" d="M3.5 3.5l17 17"/></svg>"##;

const DMS_QUERY: &str = "SELECT k, json_extract(CAST(v AS TEXT), '$.recipient_ids[0]') FROM \
                         channels WHERE json_extract(CAST(v AS TEXT), '$.type') = 1";

#[derive(Clone, Copy, sunbird_sdk::Choice)]
enum InboxSize {
   #[choice(value = "25", label = "25 messages")]
   Small,
   #[choice(value = "50", label = "50 messages")]
   Medium,
   #[choice(value = "100", label = "100 messages")]
   Large,
   #[choice(value = "200", label = "200 messages")]
   Huge,
}

impl InboxSize {
   const fn count(self) -> usize {
      match self {
         Self::Small => 25,
         Self::Medium => 50,
         Self::Large => 100,
         Self::Huge => 200,
      }
   }
}

#[derive(Clone, Copy, sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "autoOnScreenshare",
      title = "Auto mode on screenshare",
      description = "Turn hiding on when you start screensharing, and off again when you stop",
      default = false
   )]
   auto:       bool,
   #[setting(
      key = "silenceServers",
      title = "Silence their server messages",
      description = "While hiding is on, messages from hidden people in servers and group DMs, \
                     and every message in a hidden server, are marked silent on this device so \
                     they show no popup and play no sound",
      default = true
   )]
   silence:    bool,
   #[setting(
      key = "blurInboxWhileSharing",
      title = "Cover the inbox while screensharing",
      description = "The TraceHide page shows nothing until you press Show anyway",
      default = true
   )]
   cover:      bool,
   #[setting(
      key = "hideBadgeCountWhileSharing",
      title = "Hide the count while screensharing",
      description = "The header button's menu says there are new messages, not how many",
      default = true
   )]
   no_count:   bool,
   #[setting(
      key = "inboxSize",
      title = "Inbox size",
      description = "How many messages the inbox keeps",
      default = InboxSize::Large
   )]
   inbox_size: InboxSize,
   #[setting(
      key = "showPanicButton",
      title = "Show the Panic button",
      description = "In the header button's menu and on the TraceHide page. After two \
                     confirmations it closes the DMs of everyone on your list",
      default = true
   )]
   panic:      bool,
   #[setting(
      key = "hideDmRows",
      title = "Hide their DM rows (experimental)",
      description = "Experimental. While hiding is on, tells this client that their DMs were \
                     closed, and brings them back when hiding goes off. Nothing is sent to \
                     Discord. Turn hiding off before you disable the plugin, or the rows stay \
                     gone until Discord restarts. Use it with one signed-in account only: with \
                     several, a DM brought back can also show up in the other accounts' lists \
                     until Discord restarts",
      default = false
   )]
   hide_rows:  bool,
}

#[derive(Clone, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Entry {
   id:   u64,
   name: String,
}

#[derive(Default, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Hidden {
   #[json(default)]
   users:  Vec<Entry>,
   #[json(default)]
   guilds: Vec<Entry>,
}

/// A message that was stopped or silenced, as the inbox keeps it.
#[derive(Clone, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Letter {
   id:      u64,
   channel: u64,
   /// 0 in a DM.
   guild:   u64,
   author:  u64,
   name:    String,
   content: String,
   at:      u64,
   read:    bool,
}

/// A DM this client was told is closed, with the channel to bring it back with.
#[derive(Clone, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct SavedRow {
   account: u64,
   channel: u64,
   user:    u64,
   json:    String,
}

#[derive(Clone, Copy)]
enum Tap {
   OpenDm(u64),
   Unhide(u64),
   UnhideGuild(u64),
   Jump {
      guild:   u64,
      channel: u64,
      message: u64,
   },
}

struct Page {
   scroll:   Node,
   body:     Node,
   revealed: bool,
   _mounted: Mounted,
}

#[derive(Default)]
struct State {
   /// The account `hidden` and `inbox` belong to, or 0 before anyone signed in.
   account: u64,
   active:  bool,
   options: Option<Options>,
   hidden:  Hidden,
   inbox:   Vec<Letter>,
   rows:    Vec<SavedRow>,
   /// The open DM channel of each person.
   dms:     HashMap<u64, u64>,
   /// Server and channel names for the inbox.
   names:   HashMap<u64, String>,
   sharing: bool,
   /// Hiding is on only because auto mode turned it on.
   auto_on: bool,
   /// An account switch was seen, so this client holds several accounts.
   several: bool,
   header:  Option<(Node, Mounted)>,
   page:    Option<Page>,
   taps:    Vec<Tap>,
}

struct Held {
   _hooks:   Vec<Subscription>,
   _rows:    Vec<Action>,
   _command: Option<Command>,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::default();
   static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

/// What `key` holds. Missing or unreadable reads as empty, so nothing is hidden.
fn read<T: FromJson + Default>(key: &str) -> T {
   let Some(json) = storage::get(key) else {
      return T::default();
   };
   T::parse(&json).unwrap_or_else(|| {
      write(
         Level::Warn,
         &format!("{key} could not be read, so it counts as empty"),
      );
      T::default()
   })
}

fn save(key: &str, json: &str) {
   if let Err(err) = storage::set(key, json) {
      write(
         Level::Warn,
         &format!("{key} was not saved: {}", err.name()),
      );
   }
}

/// Runs `run` on the state of the account in front.
fn with_state<R>(run: impl FnOnce(&mut State) -> R) -> R {
   let me = current_user().unwrap_or(0);
   STATE.with_borrow_mut(|state| {
      if state.account != me {
         state.account = me;
         state.dms.clear();
         if me == 0 {
            state.hidden = Hidden::default();
            state.inbox = Vec::new();
         } else {
            state.hidden = read(&format!("hidden-{me}"));
            state.inbox = read(&format!("inbox-{me}"));
         }
      }
      run(state)
   })
}

impl State {
   fn options(&self) -> Options {
      self.options.unwrap_or_else(Options::load)
   }

   fn listed(&self, user: u64) -> bool {
      self.hidden.users.iter().any(|entry| entry.id == user)
   }

   fn guild_listed(&self, guild: u64) -> bool {
      self.hidden.guilds.iter().any(|entry| entry.id == guild)
   }

   fn save_hidden(&self) {
      if self.account != 0 {
         save(&format!("hidden-{}", self.account), &self.hidden.to_json());
      }
   }

   fn save_inbox(&self) {
      if self.account != 0 {
         save(&format!("inbox-{}", self.account), &self.inbox.to_json());
      }
   }

   fn save_rows(&self) {
      save(ROWS_KEY, &self.rows.to_json());
   }

   fn stash(&mut self, letter: Letter) {
      if self.account == 0 || self.inbox.iter().any(|known| known.id == letter.id) {
         return;
      }
      self.inbox.insert(0, letter);
      self.inbox.truncate(self.options().inbox_size.count());
      self.save_inbox();
   }

   fn unread(&self) -> usize {
      self.inbox.iter().filter(|letter| !letter.read).count()
   }

   fn mark_read(&mut self, which: impl Fn(&Letter) -> bool) {
      let mut touched = false;
      for letter in self
         .inbox
         .iter_mut()
         .filter(|letter| !letter.read && which(letter))
      {
         letter.read = true;
         touched = true;
      }
      if touched {
         self.save_inbox();
      }
   }

   fn tap(&mut self, tap: Tap) -> u32 {
      self.taps.push(tap);
      TAPS + u32::try_from(self.taps.len() - 1).unwrap_or(0)
   }

   fn place(&self, letter: &Letter) -> String {
      if letter.guild == 0 {
         return "DM".to_owned();
      }
      let guild = self
         .hidden
         .guilds
         .iter()
         .find(|entry| entry.id == letter.guild)
         .map(|entry| &entry.name)
         .or_else(|| self.names.get(&letter.guild));
      let channel = self.names.get(&letter.channel);
      format!(
         "{} #{}",
         guild.map_or("Server", String::as_str),
         channel.map_or("channel", String::as_str)
      )
   }
}

fn id(json: &Value, key: &str) -> Option<u64> {
   json.get(key)?.unsigned()
}

fn user_name(user: &Value) -> Option<String> {
   ["global_name", "username"]
      .into_iter()
      .find_map(|key| user.get(key)?.text().filter(|name| !name.is_empty()))
}

fn cell_text(cell: &Cell) -> Option<String> {
   match cell {
      Cell::Text(text) if !text.is_empty() => Some(text.clone()),
      Cell::Integer(number) => Some(number.to_string()),
      _ => None,
   }
}

fn cell_id(cell: &Cell) -> Option<u64> {
   cell_text(cell)?.rsplit(':').next()?.parse().ok()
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
   cell_text(rows.rows.first()?.first()?)
}

/// Reads who each open DM is with. Without it calls keep ringing, and a DM is
/// only known by its message saying it is one.
async fn load_dms() {
   let rows = match sql(DMS_QUERY.to_owned(), Vec::new()).await {
      Ok(rows) => rows,
      Err(err) => {
         write(Level::Warn, &format!("could not read the open DMs: {err}"));
         return;
      },
   };
   with_state(|state| {
      state.dms = rows
         .rows
         .iter()
         .filter_map(|row| Some((row.get(1).and_then(cell_id)?, row.first().and_then(cell_id)?)))
         .collect();
      // A DM this client was told is closed may have left its cache.
      for row in &state.rows {
         if row.account == state.account {
            state.dms.insert(row.user, row.channel);
         }
      }
   });
}

/// The person and channel of a DM a channel event carries.
fn dm_in(json: &Value) -> Option<(u64, u64)> {
   if id(json, "type")? != DM {
      return None;
   }
   let channel = id(json, "id")?;
   let user = match json
      .get("recipients")
      .and_then(|users| users.items().into_iter().next())
   {
      Some(user) => id(&user, "id")?,
      None => json.get("recipient_ids")?.items().first()?.unsigned()?,
   };
   Some((user, channel))
}

fn mentions(json: &Value, me: u64) -> bool {
   let mentioned = json
      .get("mentions")
      .is_some_and(|users| users.items().iter().any(|user| id(user, "id") == Some(me)));
   mentioned
      || json
         .get("referenced_message")
         .and_then(|message| message.get("author"))
         .is_some_and(|author| id(&author, "id") == Some(me))
}

fn letter(payload: &Payload, json: &Value, author: u64) -> Option<Letter> {
   let id = payload.id()?;
   let has = |key: &str| json.get(key).is_some_and(|list| !list.items().is_empty());
   let content = payload
      .content()
      .filter(|text| !text.is_empty())
      .unwrap_or_else(|| {
         if has("attachments") {
            "[attachment]".to_owned()
         } else if has("embeds") {
            "[embed]".to_owned()
         } else {
            String::new()
         }
      });
   Some(Letter {
      id,
      channel: payload.channel()?,
      guild: payload.guild().unwrap_or(0),
      author,
      name: json
         .get("author")
         .and_then(|author| user_name(&author))
         .unwrap_or_else(|| format!("User {author}")),
      content: content.chars().take(CONTENT_LIMIT).collect(),
      at: (id >> 22) + DISCORD_EPOCH,
      read: false,
   })
}

/// A message on its way to Discord's handler. Only a hidden person's message
/// in their own DM is dropped, and only while hiding is on.
fn incoming(payload: &Payload) -> Verdict {
   let (Some(me), Some(author)) = (current_user(), payload.author()) else {
      return Verdict::Keep;
   };
   if author == me {
      return Verdict::Keep;
   }
   let guild = payload.guild();
   let found = with_state(|state| {
      if !state.active {
         return None;
      }
      let person = state.listed(author);
      if !person && !guild.is_some_and(|guild| state.guild_listed(guild)) {
         return None;
      }
      Some((
         person,
         state.dms.get(&author).copied(),
         state.options().silence,
      ))
   });
   let Some((person, dm, silence)) = found else {
      return Verdict::Keep;
   };
   let json = payload.json();
   // Group DMs are never hidden, so having no server is not enough.
   let direct = person
      && guild.is_none()
      && match dm {
         Some(dm) => payload.channel() == Some(dm),
         None => id(&json, "channel_type") == Some(DM),
      };
   if (direct || mentions(&json, me))
      && let Some(letter) = letter(payload, &json, author)
   {
      with_state(|state| state.stash(letter));
   }
   if direct {
      return Verdict::Drop;
   }
   if silence && let Some(message) = payload.message() {
      let _ = message.set_flags(message.flags() | MessageFlags::SUPPRESS_NOTIFICATIONS);
   }
   Verdict::Keep
}

/// Takes you off the ring list of a call in a hidden person's DM. The call
/// itself is untouched and can still be joined from their DM.
fn ring(payload: &Payload) {
   let Some(me) = current_user() else {
      return;
   };
   let json = payload.json();
   let Some(channel) = id(&json, "channel_id") else {
      return;
   };
   let hidden = with_state(|state| {
      state.active
         && state
            .hidden
            .users
            .iter()
            .any(|user| state.dms.get(&user.id) == Some(&channel))
   });
   if !hidden {
      return;
   }
   let Some(ringing) = json.get("ringing").map(|list| list.items()) else {
      return;
   };
   let kept: Vec<String> = ringing
      .iter()
      .filter(|user| user.unsigned() != Some(me))
      .map(|user| user.to_text())
      .collect();
   if kept.len() == ringing.len() {
      return;
   }
   let Some(copy) = Value::parse(&json.to_text()) else {
      return;
   };
   if !copy.set("ringing", &format!("[{}]", kept.join(","))) {
      return;
   }
   if let Err(err) = set_raw_json(payload, &copy.to_text()) {
      write(
         Level::Warn,
         &format!("the call still rings: {}", err.name()),
      );
   }
}

/// The channel as Discord has it now, when it is the DM `channel`.
async fn fetch_dm(channel: u64) -> Option<String> {
   let response = get(format!("/channels/{channel}")).await.ok()?;
   if !(200..300).contains(&response.status) {
      return None;
   }
   let json = Value::parse(&response.body)?;
   (id(&json, "id") == Some(channel) && id(&json, "type") == Some(DM)).then_some(response.body)
}

/// Tells this client the DMs of hidden people were closed, saving each channel
/// first so it can be brought back.
async fn hide_rows() {
   let Some(me) = current_user() else {
      return;
   };
   let wanted = |state: &State, user: u64| {
      state.account == me
         && state.active
         && !state.several
         && state.options().hide_rows
         && state.listed(user)
   };
   let targets: Vec<(u64, u64)> = with_state(|state| {
      state
         .hidden
         .users
         .iter()
         .filter_map(|user| Some((user.id, *state.dms.get(&user.id)?)))
         .filter(|&(user, channel)| {
            wanted(state, user) && state.rows.iter().all(|row| row.channel != channel)
         })
         .collect()
   });
   for (user, channel) in targets {
      let Some(json) = fetch_dm(channel).await else {
         write(
            Level::Warn,
            "a DM could not be read, so its row stays",
         );
         continue;
      };
      with_state(|state| {
         if !wanted(state, user) || state.rows.iter().any(|row| row.channel == channel) {
            return;
         }
         state.rows.push(SavedRow {
            account: me,
            channel,
            user,
            json: json.clone(),
         });
         state.save_rows();
         if let Err(err) = enqueue(Event::ChannelDelete.name(), &json) {
            write(
               Level::Warn,
               &format!("a DM row was not hidden: {}", err.name()),
            );
            state.rows.pop();
            state.save_rows();
         }
      });
   }
}

/// Hides again the rows a new session of this account brought back.
fn hide_saved_rows() {
   with_state(|state| {
      if !state.active || state.several || !state.options().hide_rows {
         return;
      }
      for row in &state.rows {
         if row.account == state.account && state.listed(row.user) {
            let _ = enqueue(Event::ChannelDelete.name(), &row.json);
         }
      }
   });
}

/// Brings back the DM rows of `only`, or of everyone. A row that could not be
/// queued stays saved for the next try.
async fn restore_rows(only: Option<u64>) -> bool {
   let me = current_user();
   let rows: Vec<SavedRow> = with_state(|state| {
      state
         .rows
         .iter()
         .filter(|row| only.is_none_or(|user| row.user == user))
         .cloned()
         .collect()
   });
   let any = !rows.is_empty();
   for row in rows {
      // The channel as it is now knows its last message, so the DM shows as unread.
      let fresh = if Some(row.account) == me { fetch_dm(row.channel).await } else { None };
      let json = fresh.unwrap_or(row.json);
      match enqueue(Event::ChannelCreate.name(), &json) {
         Ok(()) => {
            with_state(|state| {
               state.rows.retain(|saved| saved.channel != row.channel);
               state.save_rows();
            });
         },
         Err(err) => {
            write(
               Level::Warn,
               &format!("a DM row was not brought back: {}", err.name()),
            );
         },
      }
   }
   any
}

/// Puts the rows the way hiding and the setting say, after a start or a READY.
async fn settle_rows() {
   let hide = with_state(|state| state.active && state.options().hide_rows);
   if hide {
      hide_saved_rows();
      hide_rows().await;
   } else {
      restore_rows(None).await;
   }
}

fn header_look(active: bool) -> Component {
   Component::Button(Button {
      label:    if active { "TraceHide: hiding" } else { "TraceHide: off" }.to_owned(),
      icon:     Some(Icon::Svg(if active { EYE_OFF } else { EYE }.to_owned())),
      style:    ButtonStyle::Icon,
      active,
      disabled: false,
   })
}

async fn set_active(on: bool, announce: bool) {
   let changed = with_state(|state| {
      if state.active == on {
         return false;
      }
      state.active = on;
      save(ACTIVE_KEY, if on { "true" } else { "false" });
      if let Some((node, _)) = &state.header {
         let _ = node.update(&header_look(on));
      }
      redraw(state);
      true
   });
   if !changed {
      return;
   }
   if on {
      hide_rows().await;
      if announce {
         toast("TraceHide is hiding");
      }
      return;
   }
   restore_rows(None).await;
   let (unread, sharing) = with_state(|state| (state.unread(), state.sharing));
   if unread > 0 && !sharing {
      toast(&format!("TraceHide is off. {unread} new in the inbox"));
   } else if announce {
      toast("TraceHide is off");
   }
}

/// Your own voice state says whether you are live. Auto mode turns hiding on
/// then, and off again only if it was auto mode that turned it on.
async fn voice(json: &Value) {
   let Some(me) = current_user() else {
      return;
   };
   if id(json, "user_id") != Some(me) {
      return;
   }
   let live = id(json, "channel_id").is_some()
      && json.get("self_stream").and_then(|live| live.boolean()) == Some(true);
   let turn = with_state(|state| {
      if state.sharing == live {
         return None;
      }
      state.sharing = live;
      redraw(state);
      if live {
         (state.options().auto && !state.active).then(|| {
            state.auto_on = true;
            true
         })
      } else if state.auto_on {
         state.auto_on = false;
         state.active.then_some(false)
      } else {
         None
      }
   });
   if let Some(on) = turn {
      set_active(on, false).await;
   }
}

async fn hide_user(user: u64) -> String {
   let Some(me) = current_user() else {
      return "You are not signed in yet.".to_owned();
   };
   if user == me {
      return "You can't hide yourself.".to_owned();
   }
   if with_state(|state| state.listed(user)) {
      return "They are already hidden.".to_owned();
   }
   let name = lookup("users", &["global_name", "username"], user)
      .await
      .unwrap_or_else(|| format!("User {user}"));
   with_state(|state| {
      if !state.listed(user) {
         state.hidden.users.push(Entry {
            id:   user,
            name: name.clone(),
         });
         state.save_hidden();
      }
   });
   load_dms().await;
   hide_rows().await;
   with_state(redraw);
   format!("{name} is hidden while hiding is on.")
}

async fn unhide_user(user: u64) -> String {
   let removed = with_state(|state| {
      let before = state.hidden.users.len();
      state.hidden.users.retain(|entry| entry.id != user);
      let removed = state.hidden.users.len() != before;
      if removed {
         state.save_hidden();
      }
      removed
   });
   restore_rows(Some(user)).await;
   with_state(redraw);
   if removed { "They are no longer hidden." } else { "They were not hidden." }.to_owned()
}

async fn hide_guild(guild: u64) -> String {
   if current_user().is_none() {
      return "You are not signed in yet.".to_owned();
   }
   if with_state(|state| state.guild_listed(guild)) {
      return "This server is already hidden.".to_owned();
   }
   let name = lookup("guilds", &["properties.name", "name"], guild)
      .await
      .unwrap_or_else(|| format!("Server {guild}"));
   with_state(|state| {
      if !state.guild_listed(guild) {
         state.hidden.guilds.push(Entry {
            id:   guild,
            name: name.clone(),
         });
         state.save_hidden();
      }
      redraw(state);
   });
   format!("{name} is silenced while hiding is on. It stays in your server list.")
}

fn unhide_guild(guild: u64) -> String {
   with_state(|state| {
      let before = state.hidden.guilds.len();
      state.hidden.guilds.retain(|entry| entry.id != guild);
      let removed = state.hidden.guilds.len() != before;
      if removed {
         state.save_hidden();
      }
      redraw(state);
      if removed { "This server is no longer hidden." } else { "This server was not hidden." }
         .to_owned()
   })
}

fn choice(label: &str, danger: bool) -> Choice {
   Choice {
      label: label.to_owned(),
      icon: None,
      danger,
   }
}

/// Closes the DM of everyone on the list, after two confirmations. The same
/// as the X on a DM: nothing is deleted, and it comes back if either writes.
async fn panic() {
   let targets: Vec<u64> = with_state(|state| {
      state
         .hidden
         .users
         .iter()
         .filter_map(|user| state.dms.get(&user.id).copied())
         .collect()
   });
   if targets.is_empty() {
      toast("TraceHide: no open DMs with anyone on your list.");
      return;
   }
   let count = targets.len();
   let dms = if count == 1 { "DM" } else { "DMs" };
   let first = choose(
      Some("Panic: close DMs?".to_owned()),
      Some(format!(
         "This closes {count} {dms} with the people on your TraceHide list. Messages aren't \
          deleted; the conversations just leave your DM list."
      )),
      vec![choice("Continue", true), choice("Cancel", false)],
   )
   .await;
   if first != Some(0) {
      return;
   }
   let second = choose(
      Some("Are you sure?".to_owned()),
      Some(format!(
         "Close {count} {dms} now? You can reopen them from the TraceHide page."
      )),
      vec![
         choice(&format!("Close {count} {dms}"), true),
         choice("Cancel", false),
      ],
   )
   .await;
   if second != Some(0) {
      return;
   }
   let mut closed = 0;
   for channel in targets {
      let sent = send(Write {
         method: WriteMethod::Delete,
         path:   format!("/channels/{channel}"),
         body:   None,
      })
      .await;
      match sent {
         Ok(response) if (200..300).contains(&response.status) => {
            closed += 1;
            with_state(|state| {
               state.dms.retain(|_, open| *open != channel);
               // Really closed now, so it must not be brought back.
               if state.rows.iter().any(|row| row.channel == channel) {
                  state.rows.retain(|row| row.channel != channel);
                  state.save_rows();
               }
            });
         },
         Ok(response) => {
            write(
               Level::Warn,
               &format!("Discord refused to close a DM: {}", response.status),
            );
         },
         Err(err) => {
            write(
               Level::Warn,
               &format!("a DM was not closed: {}", err.name()),
            );
         },
      }
      sleep(PANIC_GAP_MS).await;
   }
   toast(&format!(
      "TraceHide: closed {closed} DM{}.",
      if closed == 1 { "" } else { "s" }
   ));
}

async fn open_dm(user: u64) {
   // A DM this client thinks is closed has to be in its list to be opened.
   if restore_rows(Some(user)).await {
      sleep(300).await;
   }
   let mut channel = with_state(|state| state.dms.get(&user).copied());
   if channel.is_none() {
      let request = Write {
         method: WriteMethod::Post,
         path:   "/users/@me/channels".to_owned(),
         body:   Some(format!(r#"{{"recipients":["{user}"]}}"#)),
      };
      channel = match send(request).await {
         Ok(response) if (200..300).contains(&response.status) => {
            Value::parse(&response.body).and_then(|body| id(&body, "id"))
         },
         _ => None,
      };
   }
   let Some(channel) = channel else {
      toast("The DM could not be opened");
      return;
   };
   with_state(|state| {
      state.dms.insert(user, channel);
      state.mark_read(|letter| letter.channel == channel);
      redraw(state);
   });
   if open_url(&format!("discord://-/channels/@me/{channel}")).is_err() {
      toast("The DM is in your DM list");
   }
}

fn ago(then: u64) -> String {
   let minutes = now().saturating_sub(then) / 60_000;
   match minutes {
      0 => "just now".to_owned(),
      1..60 => format!("{minutes}m ago"),
      60..1440 => format!("{}h ago", minutes / 60),
      _ => format!("{}d ago", minutes / 1440),
   }
}

const fn stack(gap: Space, align: Align) -> Stack {
   Stack {
      gap,
      align,
      wrap: false,
   }
}

fn text(value: String, style: TextStyle) -> Result<Node, UiError> {
   Node::create(
      INERT,
      &Component::Text(Text {
         value,
         style,
         color: None,
      }),
   )
}

fn button(tag: u32, label: &str, style: ButtonStyle) -> Result<Node, UiError> {
   Node::create(
      tag,
      &Component::Button(Button {
         label: label.to_owned(),
         icon: None,
         style,
         active: false,
         disabled: false,
      }),
   )
}

fn line() -> Result<Node, UiError> {
   Node::create(INERT, &Component::Row(stack(Space::Md, Align::Center)))
}

fn people(state: &mut State, body: &Node) -> Result<(), UiError> {
   body.insert(&text("People".to_owned(), TextStyle::Heading)?, None);
   if state.hidden.users.is_empty() {
      body.insert(
         &text(
            "Nobody yet. Hide someone from the menu on them, or with /tracehide hide.".to_owned(),
            TextStyle::Muted,
         )?,
         None,
      );
   }
   for user in state.hidden.users.clone() {
      let row = line()?;
      row.insert(&text(user.name, TextStyle::Body)?, None);
      let unread = state
         .inbox
         .iter()
         .filter(|letter| !letter.read && letter.guild == 0 && letter.author == user.id)
         .count();
      if unread > 0 {
         row.insert(&text(format!("{unread} new"), TextStyle::Muted)?, None);
      }
      let open = state.tap(Tap::OpenDm(user.id));
      row.insert(&button(open, "Open DM", ButtonStyle::Secondary)?, None);
      let unhide = state.tap(Tap::Unhide(user.id));
      row.insert(&button(unhide, "Unhide", ButtonStyle::Ghost)?, None);
      body.insert(&row, None);
   }
   if state.hidden.guilds.is_empty() {
      return Ok(());
   }
   body.insert(&text("Servers".to_owned(), TextStyle::Heading)?, None);
   for guild in state.hidden.guilds.clone() {
      let row = line()?;
      row.insert(&text(guild.name, TextStyle::Body)?, None);
      let unhide = state.tap(Tap::UnhideGuild(guild.id));
      row.insert(&button(unhide, "Unhide", ButtonStyle::Ghost)?, None);
      body.insert(&row, None);
   }
   Ok(())
}

fn inbox(state: &mut State, body: &Node) -> Result<(), UiError> {
   let top = line()?;
   top.insert(&text("Inbox".to_owned(), TextStyle::Heading)?, None);
   if !state.inbox.is_empty() {
      top.insert(&button(MARK_READ, "Mark read", ButtonStyle::Ghost)?, None);
      top.insert(&button(CLEAR, "Clear", ButtonStyle::Ghost)?, None);
   }
   body.insert(&top, None);
   if state.inbox.is_empty() {
      body.insert(
         &text(
            "Their DMs and mentions of you land here while hiding is on.".to_owned(),
            TextStyle::Muted,
         )?,
         None,
      );
   }
   // One group per person and channel, the one written in last first.
   let mut groups: Vec<Vec<Letter>> = Vec::new();
   for letter in state.inbox.clone() {
      match groups.iter_mut().find(|group| {
         group
            .first()
            .is_some_and(|first| first.author == letter.author && first.channel == letter.channel)
      }) {
         Some(group) => group.push(letter),
         None => groups.push(vec![letter]),
      }
   }
   for group in groups {
      let Some(first) = group.first() else {
         continue;
      };
      let head = line()?;
      head.insert(&text(first.name.clone(), TextStyle::Label)?, None);
      head.insert(&text(state.place(first), TextStyle::Muted)?, None);
      let open = state.tap(if first.guild == 0 {
         Tap::OpenDm(first.author)
      } else {
         Tap::Jump {
            guild:   first.guild,
            channel: first.channel,
            message: first.id,
         }
      });
      head.insert(&button(open, "Open", ButtonStyle::Secondary)?, None);
      body.insert(&head, None);
      for letter in &group {
         let style = if letter.read { TextStyle::Muted } else { TextStyle::Body };
         body.insert(
            &text(format!("{}: {}", ago(letter.at), letter.content), style)?,
            None,
         );
      }
   }
   Ok(())
}

fn body(state: &mut State, revealed: bool) -> Result<Node, UiError> {
   state.taps.clear();
   let options = state.options();
   let body = Node::create(INERT, &Component::Column(stack(Space::Md, Align::Stretch)))?;
   let top = line()?;
   let (status, label, style) = if state.active {
      ("Hiding is on", "Turn hiding off", ButtonStyle::Secondary)
   } else {
      ("Hiding is off", "Turn hiding on", ButtonStyle::Primary)
   };
   top.insert(&text(status.to_owned(), TextStyle::Body)?, None);
   top.insert(&button(TOGGLE, label, style)?, None);
   body.insert(&top, None);
   if state.sharing && options.cover && !revealed {
      body.insert(
         &text(
            "Hidden while you're screensharing".to_owned(),
            TextStyle::Muted,
         )?,
         None,
      );
      body.insert(&button(REVEAL, "Show anyway", ButtonStyle::Secondary)?, None);
      return Ok(body);
   }
   people(state, &body)?;
   body.insert(&Node::create(INERT, &Component::Divider)?, None);
   inbox(state, &body)?;
   if options.panic {
      body.insert(&Node::create(INERT, &Component::Divider)?, None);
      body.insert(
         &text(
            "Panic closes the DM of everyone on your list, like the X on a DM. Messages aren't \
             deleted."
               .to_owned(),
            TextStyle::Muted,
         )?,
         None,
      );
      body.insert(&button(PANIC, "Panic", ButtonStyle::Danger)?, None);
   }
   Ok(body)
}

fn redraw(state: &mut State) {
   let Some(mut page) = state.page.take() else {
      return;
   };
   match body(state, page.revealed) {
      Ok(new) => {
         page.scroll.remove(&page.body);
         page.scroll.insert(&new, None);
         page.body = new;
      },
      Err(err) => {
         write(
            Level::Warn,
            &format!("the page was not redrawn: {}", err.name()),
         );
      },
   }
   state.page = Some(page);
}

/// Reads the names of the servers and channels the inbox mentions.
async fn learn_names() {
   let wanted: Vec<(u64, bool)> = with_state(|state| {
      let mut wanted = Vec::new();
      for letter in state.inbox.iter().filter(|letter| letter.guild != 0) {
         for (id, guild) in [(letter.guild, true), (letter.channel, false)] {
            if !state.names.contains_key(&id) && !wanted.contains(&(id, guild)) {
               wanted.push((id, guild));
            }
         }
      }
      wanted
   });
   for (id, guild) in wanted {
      let name = if guild {
         lookup("guilds", &["properties.name", "name"], id).await
      } else {
         lookup("channels", &["name"], id).await
      };
      if let Some(name) = name {
         with_state(|state| state.names.insert(id, name));
      }
   }
}

async fn show() -> Result<(), UiError> {
   learn_names().await;
   with_state(|state| {
      let root = Node::create(PAGE, &Component::Column(stack(Space::Md, Align::Stretch)))?;
      let scroll = Node::create(
         INERT,
         &Component::Scroll(Scroll {
            max_height: None,
            columns:    1,
         }),
      )?;
      let body = body(state, false)?;
      scroll.insert(&body, None);
      root.insert(&scroll, None);
      state.page = Some(Page {
         _mounted: open_page("TraceHide", &root)?,
         scroll,
         body,
         revealed: false,
      });
      Ok(())
   })
}

/// The header button's menu: the switch, the page, and Panic.
async fn header_menu() {
   let (active, unread, sharing, options) = with_state(|state| {
      (
         state.active,
         state.unread(),
         state.sharing,
         state.options(),
      )
   });
   let page = match unread {
      0 => "Hidden people and inbox".to_owned(),
      _ if sharing && options.no_count => "Hidden people and inbox (new)".to_owned(),
      _ => format!("Hidden people and inbox ({unread} new)"),
   };
   let mut rows = vec![
      choice(
         if active { "Turn hiding off" } else { "Turn hiding on" },
         false,
      ),
      choice(&page, false),
   ];
   if options.panic {
      rows.push(choice("Panic: close their DMs", true));
   }
   match choose(Some("TraceHide".to_owned()), None, rows).await {
      Some(0) => set_active(!active, true).await,
      Some(1) => {
         if let Err(err) = show().await {
            toast(&format!("TraceHide: {}", err.name()));
         }
      },
      Some(2) => panic().await,
      _ => {},
   }
}

async fn tapped(tap: Tap) {
   match tap {
      Tap::OpenDm(user) => open_dm(user).await,
      Tap::Unhide(user) => toast(&unhide_user(user).await),
      Tap::UnhideGuild(guild) => toast(&unhide_guild(guild)),
      Tap::Jump {
         guild,
         channel,
         message,
      } => {
         with_state(|state| {
            state.mark_read(|letter| letter.channel == channel);
            redraw(state);
         });
         if open_url(&format!(
            "discord://-/channels/{guild}/{channel}/{message}"
         ))
         .is_err()
         {
            toast("The message could not be opened");
         }
      },
   }
}

fn menu_row(label: &str, icon: &str) -> MenuAction {
   MenuAction {
      row:         Choice {
         label:  label.to_owned(),
         icon:   Some(Icon::Svg(icon.to_owned())),
         danger: false,
      },
      priority:    0,
      conditional: true,
      children:    Vec::new(),
   }
}

fn command_shape() -> CommandShape {
   let person = |description: &str| {
      vec![CommandOption {
         name: "user".to_owned(),
         description: description.to_owned(),
         kind: OptionKind::User,
         required: true,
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
      leaf("open", "Show your hidden people and the inbox", Vec::new()),
      leaf("on", "Turn hiding on", Vec::new()),
      leaf("off", "Turn hiding off", Vec::new()),
      leaf("hide", "Hide a person", person("Who to hide")),
      leaf(
         "unhide",
         "Stop hiding a person",
         person("Who to stop hiding"),
      ),
      leaf(
         "server",
         "Hide or unhide the server you are in",
         Vec::new(),
      ),
      leaf(
         "panic",
         "Close the DMs of everyone on your list",
         Vec::new(),
      ),
   ])
}

/// What the page would show, for where it cannot open.
fn summary() -> String {
   with_state(|state| {
      let names = |entries: &[Entry]| {
         if entries.is_empty() {
            "none".to_owned()
         } else {
            entries
               .iter()
               .map(|entry| entry.name.clone())
               .collect::<Vec<_>>()
               .join(", ")
         }
      };
      format!(
         "Hiding is {}.\nPeople: {}\nServers: {}\nInbox: {} new of {}",
         if state.active { "on" } else { "off" },
         names(&state.hidden.users),
         names(&state.hidden.guilds),
         state.unread(),
         state.inbox.len()
      )
   })
}

struct TraceHide;

#[sunbird_sdk::plugin(
   grants: [rewrite, discord_write],
   description: "Hide chosen people and servers while you screenshare: their DMs wait in an inbox, with no notification, unread badge or ringing call, and auto mode hides when you go live. Use the eye in the header, the menu on a person or server, or /tracehide",
   version: "1.0.0",
   author: "binn",
   settings: Options,
)]
impl Plugin for TraceHide {
   async fn init() -> Result<(), String> {
      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      let active = storage::get(ACTIVE_KEY)
         .and_then(|json| bool::parse(&json))
         .unwrap_or(true);
      STATE.with_borrow_mut(|state| {
         state.active = active;
         state.options = Some(Options::load());
         state.rows = read(ROWS_KEY);
      });

      let mut hooks = vec![
         intercept(MESSAGE, Event::MessageCreate.name(), all)
            .map_err(|err| format!("messages can not be stopped: {}", err.name()))?,
      ];
      for event in [Event::CallCreate.name(), "CALL_UPDATE"] {
         match intercept(CALL, event, all) {
            Ok(hook) => hooks.push(hook),
            Err(err) => write(Level::Warn, &format!("no {event}: {}", err.name())),
         }
      }
      for (tag, event) in [
         (READY, Event::Ready),
         (READY, Event::ReadySupplemental),
         (CHANNEL_CREATED, Event::ChannelCreate),
         (CHANNEL_DELETED, Event::ChannelDelete),
         (VOICE, Event::VoiceStateUpdate),
      ] {
         match subscribe(tag, event.name(), all) {
            Ok(hook) => hooks.push(hook),
            Err(err) => write(Level::Warn, &format!("no {}: {}", event.name(), err.name())),
         }
      }

      let mut rows = Vec::new();
      for (tag, target, label, icon) in [
         (HIDE_USER, MenuTarget::User, "Hide with TraceHide", EYE_OFF),
         (UNHIDE_USER, MenuTarget::User, "Unhide from TraceHide", EYE),
         (
            HIDE_GUILD,
            MenuTarget::Guild,
            "Hide Server with TraceHide",
            EYE_OFF,
         ),
         (
            UNHIDE_GUILD,
            MenuTarget::Guild,
            "Unhide Server from TraceHide",
            EYE,
         ),
      ] {
         match add_menu_action(tag, target, &menu_row(label, icon)) {
            Ok(row) => rows.push(row),
            Err(UiError::NotOnThisPlatform) => {},
            Err(err) => write(Level::Warn, &format!("no menu row: {}", err.name())),
         }
      }

      let command = declare_command(
         0,
         "tracehide",
         "Hide people and servers, and read what arrived meanwhile",
         None,
         &command_shape(),
      )
      .inspect_err(|err| write(Level::Warn, &format!("/tracehide was not declared: {err:?}")))
      .ok();

      let header = Node::create(HEADER, &header_look(active))
         .and_then(|node| {
            let mounted = mount(Slot::HeaderActions.name(), &node)?;
            Ok((node, mounted))
         })
         .inspect_err(|err| write(Level::Info, &format!("no header button: {}", err.name())))
         .ok();
      STATE.with_borrow_mut(|state| state.header = header);
      HELD.set(Some(Held {
         _hooks:   hooks,
         _rows:    rows,
         _command: command,
      }));

      load_dms().await;
      settle_rows().await;
      Ok(())
   }

   fn rewrite(tag: u32, payload: &Payload) -> Verdict {
      match tag {
         MESSAGE => incoming(payload),
         CALL => {
            ring(payload);
            Verdict::Keep
         },
         _ => Verdict::Keep,
      }
   }

   async fn gateway_event(tag: u32, payload: &Payload) {
      match tag {
         READY => {
            load_dms().await;
            settle_rows().await;
         },
         CHANNEL_CREATED => {
            let Some((user, channel)) = dm_in(&payload.json()) else {
               return;
            };
            let hidden = with_state(|state| {
               state.dms.insert(user, channel);
               state.listed(user)
            });
            if hidden {
               hide_rows().await;
            }
         },
         CHANNEL_DELETED => {
            let Some(channel) = id(&payload.json(), "id") else {
               return;
            };
            with_state(|state| {
               state.dms.retain(|_, open| *open != channel);
               // Closed for real, so there is nothing to bring back.
               if state.rows.iter().any(|row| row.channel == channel) {
                  state.rows.retain(|row| row.channel != channel);
                  state.save_rows();
               }
            });
         },
         VOICE => voice(&payload.json()).await,
         _ => {},
      }
   }

   async fn account_switched(_user: u64) {
      // A DM brought back reaches every signed-in account's list, so the rows already hidden
      // stay as they are until hiding goes off, and no more are hidden this session.
      with_state(|state| {
         if !state.several && !state.rows.is_empty() {
            write(
               Level::Warn,
               "several accounts are signed in, so no more DM rows are hidden",
            );
         }
         state.several = true;
         state.page = None;
         state.taps.clear();
      });
      load_dms().await;
   }

   async fn setting_changed(key: OptionsKey, settings: Options) {
      with_state(|state| {
         state.options = Some(settings);
         if matches!(key, OptionsKey::InboxSize) {
            state.inbox.truncate(settings.inbox_size.count());
            state.save_inbox();
         }
         redraw(state);
      });
      if matches!(key, OptionsKey::HideRows) {
         settle_rows().await;
      }
   }

   fn menu_action_visible(tag: u32, _target: MenuTarget, id: u64) -> bool {
      let me = current_user();
      with_state(|state| {
         match tag {
            HIDE_USER => Some(id) != me && !state.listed(id),
            UNHIDE_USER => state.listed(id),
            HIDE_GUILD => !state.guild_listed(id),
            UNHIDE_GUILD => state.guild_listed(id),
            _ => false,
         }
      })
   }

   async fn menu_action(tag: u32, _child: Option<u32>, _target: MenuTarget, id: u64) {
      let said = match tag {
         HIDE_USER => hide_user(id).await,
         UNHIDE_USER => unhide_user(id).await,
         HIDE_GUILD => hide_guild(id).await,
         UNHIDE_GUILD => unhide_guild(id),
         _ => return,
      };
      toast(&said);
   }

   async fn invoked(_tag: u32, invocation: Invocation, place: Place) -> Outcome {
      let user = invocation
         .arguments
         .iter()
         .find_map(|argument| {
            match argument.value {
               OptionValue::User(id) => Some(id),
               _ => None,
            }
         });
      let reply = match (invocation.path.first().map(String::as_str), user) {
         (Some("open"), _) => {
            return match show().await {
               Ok(()) => Outcome::None,
               Err(_) => Outcome::Reply(summary()),
            };
         },
         (Some("on"), _) => {
            set_active(true, false).await;
            "TraceHide is hiding.".to_owned()
         },
         (Some("off"), _) => {
            set_active(false, false).await;
            "TraceHide is off.".to_owned()
         },
         (Some("hide"), Some(user)) => hide_user(user).await,
         (Some("unhide"), Some(user)) => unhide_user(user).await,
         (Some("server"), _) => {
            match place.guild {
               Some(guild) if with_state(|state| state.guild_listed(guild)) => unhide_guild(guild),
               Some(guild) => hide_guild(guild).await,
               None => "Run this in the server to hide.".to_owned(),
            }
         },
         (Some("panic"), _) => {
            panic().await;
            return Outcome::None;
         },
         _ => {
            "Use `/tracehide open`, `on`, `off`, `hide`, `unhide`, `server` or `panic`.".to_owned()
         },
      };
      Outcome::Reply(reply)
   }

   async fn ui_event(tag: u32, event: UiEvent, _place: Place) {
      match (tag, event) {
         (HEADER, UiEvent::Press) => header_menu().await,
         (PAGE, UiEvent::Dismissed) => {
            with_state(|state| {
               state.page = None;
               state.taps.clear();
            });
         },
         (TOGGLE, UiEvent::Press) => {
            let active = with_state(|state| state.active);
            set_active(!active, false).await;
         },
         (REVEAL, UiEvent::Press) => {
            with_state(|state| {
               if let Some(page) = state.page.as_mut() {
                  page.revealed = true;
               }
               redraw(state);
            });
         },
         (MARK_READ, UiEvent::Press) => {
            with_state(|state| {
               state.mark_read(|_| true);
               redraw(state);
            });
         },
         (CLEAR, UiEvent::Press) => {
            with_state(|state| {
               state.inbox.clear();
               state.save_inbox();
               redraw(state);
            });
         },
         (PANIC, UiEvent::Press) => panic().await,
         (TAPS.., UiEvent::Press) => {
            let tap = with_state(|state| {
               state
                  .taps
                  .get(usize::try_from(tag - TAPS).ok()?)
                  .copied()
            });
            if let Some(tap) = tap {
               tapped(tap).await;
            }
         },
         _ => {},
      }
   }
}
