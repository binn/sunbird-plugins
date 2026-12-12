use std::{
   cell::{
      Cell as Flag,
      RefCell,
   },
   collections::{
      BTreeMap,
      BTreeSet,
   },
};

use exports::sunbird::plugin::{
   commands_handler::Outcome,
   ui_handler::Event,
};
use sunbird::plugin::{
   commands::{
      Command,
      register,
   },
   discord::get,
   discord_write::{
      Write,
      WriteMethod,
      send,
   },
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::{
      current_user,
      local_offset,
      now,
      sleep,
   },
   json::Value,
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
      Align,
      Button,
      ButtonStyle,
      Component,
      Input,
      InputStyle,
      Mounted,
      Node,
      Scroll,
      Space,
      Stack,
      Text,
      TextStyle,
      mount,
      open_page,
      open_url,
      toast,
   },
};
use sunbird_sdk::{
   Event as Gateway,
   Slot,
};

// Like the Vencord RecentUnreplied. The title bar popout becomes a header
// button (and `/unreplied`) that opens a page, and the DMs come from the
// client's cache, with a history request only for the ones it has not loaded.

const CHECKED_KEY: &str = "checked";
const DISMISSED_KEY: &str = "dismissed";

const HEADER: u32 = 0;
const ROOT: u32 = 1;
/// A conversation's nodes are tagged from here: four tags per slot, in `Part` order.
const ROWS: u32 = 16;

const CREATED: u32 = 0;
const READY: u32 = 1;

// Pause between history requests, so checking many DMs looks like clicking through them
const LOAD_DELAY_MS: u32 = 400;
// What the client itself asks for when a channel opens
const HISTORY: &str = "limit=50";
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;
const DM_KEYS: (&str, &str) = ("00000000000000000000:", "00000000000000000000;");

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "conversations",
      title = "Conversations",
      description = "How many of your most recent DMs to check for a missing reply (1 to 30)",
      default = 15.0
   )]
   conversations: f64,
   #[setting(
      key = "messages",
      title = "Messages shown",
      description = "How many recent messages to show for each conversation (1 to 10)",
      default = 8.0
   )]
   messages:      f64,
   #[setting(
      key = "mark-read",
      title = "Dismiss marks as read",
      description = "Dismissing a conversation also marks it read on Discord",
      default = true
   )]
   mark_read:     bool,
}

impl Options {
   fn conversations(&self) -> usize {
      self.conversations.clamp(1.0, 30.0) as usize
   }

   fn messages(&self) -> usize {
      self.messages.clamp(1.0, 10.0) as usize
   }
}

/// Who wrote the newest message of a DM, kept across restarts so a DM with
/// nothing new since is not asked about again.
#[derive(Clone, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Last {
   id:     u64,
   author: u64,
   bot:    bool,
}

struct Message {
   id:     u64,
   author: u64,
   name:   String,
   bot:    bool,
   text:   String,
}

impl Message {
   fn last(&self) -> Last {
      Last {
         id:     self.id,
         author: self.author,
         bot:    self.bot,
      }
   }
}

struct Conversation {
   id:        u64,
   name:      String,
   /// The newest message the client knows of, loaded or not.
   newest:    u64,
   ack:       u64,
   last:      Option<Last>,
   /// The last few messages, oldest first.
   messages:  Vec<Message>,
   /// `newest` as it was when the history was last asked for.
   requested: u64,
}

impl Conversation {
   fn stale(&self) -> bool {
      self
         .messages
         .last()
         .is_none_or(|message| message.id < self.newest)
   }

   /// What a dismissal remembers: a newer message brings the conversation back.
   fn key(&self) -> u64 {
      self.last.as_ref().map_or(self.newest, |last| last.id)
   }

   fn unread(&self, me: u64) -> usize {
      self
         .messages
         .iter()
         .filter(|message| message.id > self.ack && message.author != me)
         .count()
   }
}

#[derive(Clone, Copy)]
enum Part {
   Reply,
   Send,
   Open,
   Dismiss,
}

impl Part {
   const fn of(tag: u32) -> Self {
      match (tag - ROWS) % 4 {
         0 => Self::Reply,
         1 => Self::Send,
         2 => Self::Open,
         _ => Self::Dismiss,
      }
   }
}

struct Entry {
   column: Node,
   title:  Node,
   lines:  Node,
   input:  Node,
   /// The newest message, how many are shown and how many are unread, as drawn.
   drawn:  (u64, usize, usize),
}

struct Page {
   _mounted: Mounted,
   status:   Node,
   list:     Node,
   entries:  BTreeMap<u64, Entry>,
}

struct HeaderButton {
   node:     Node,
   _mounted: Mounted,
   count:    usize,
}

#[derive(Default)]
struct State {
   conversations: Vec<Conversation>,
   checked:       BTreeMap<u64, Last>,
   dismissed:     BTreeMap<u64, u64>,
   /// The channel each slot of row tags belongs to, for as long as the plugin runs.
   slots:         Vec<u64>,
   drafts:        BTreeMap<u64, String>,
   sending:       BTreeSet<u64>,
   button:        Option<HeaderButton>,
   page:          Option<Page>,
   command:       Option<Command>,
   subscriptions: Vec<Subscription>,
}

impl State {
   fn waiting(&self, conversation: &Conversation, me: u64) -> bool {
      if self.dismissed.get(&conversation.id) == Some(&conversation.key()) {
         return false;
      }
      match &conversation.last {
         Some(last) => last.author != me && !last.bot,
         // Not loaded yet. An unread DM can only end with someone else's message
         None => conversation.ack < conversation.newest,
      }
   }

   fn conversation(&mut self, id: u64) -> Option<&mut Conversation> {
      self
         .conversations
         .iter_mut()
         .find(|conversation| conversation.id == id)
   }

   fn slot(&mut self, channel: u64) -> u32 {
      let at = self
         .slots
         .iter()
         .position(|&known| known == channel)
         .unwrap_or_else(|| {
            self.slots.push(channel);
            self.slots.len() - 1
         });
      ROWS + 4 * u32::try_from(at).unwrap_or(0)
   }
}

thread_local! {
   static STATE: RefCell<State> = RefCell::default();
   static SCANNING: Flag<bool> = const { Flag::new(false) };
   static LOADING: Flag<bool> = const { Flag::new(false) };
}

fn me() -> u64 {
   current_user().unwrap_or(0)
}

fn warn(what: &str, err: &str) {
   write(Level::Warn, &format!("{what}: {err}"));
}

fn load<T: FromJson>(key: &str) -> BTreeMap<u64, T> {
   storage::get(key)
      .and_then(|json| BTreeMap::<String, T>::parse(&json))
      .unwrap_or_default()
      .into_iter()
      .filter_map(|(channel, value)| Some((channel.parse().ok()?, value)))
      .collect()
}

fn save<T: ToJson + Clone>(key: &str, map: &BTreeMap<u64, T>) {
   let json = map
      .iter()
      .map(|(channel, value)| (channel.to_string(), value.clone()))
      .collect::<BTreeMap<String, T>>()
      .to_json();
   if let Err(err) = storage::set(key, &json) {
      warn(key, err.name());
   }
}

fn save_checked() {
   STATE.with_borrow(|state| save(CHECKED_KEY, &state.checked));
}

fn text(cell: &Cell) -> Option<&str> {
   match cell {
      Cell::Text(text) => Some(text),
      Cell::Blob(bytes) => str::from_utf8(bytes).ok(),
      _ => None,
   }
}

fn number(cell: &Cell) -> u64 {
   match cell {
      Cell::Integer(number) => u64::try_from(*number).unwrap_or(0),
      other => text(other).and_then(|text| text.parse().ok()).unwrap_or(0),
   }
}

fn ids(text: &str) -> impl Iterator<Item = u64> {
   text
      .split(|c: char| !c.is_ascii_digit())
      .filter_map(|id| id.parse().ok())
}

/// A message's text as the list shows it, with what else it carries.
fn describe(content: &str, attachments: usize, stickers: usize, embeds: usize) -> String {
   let mut extras = Vec::new();
   match attachments {
      0 => {},
      1 => extras.push("1 attachment".to_owned()),
      many => extras.push(format!("{many} attachments")),
   }
   if embeds > 0 && content.is_empty() {
      extras.push("embed".to_owned());
   }
   if stickers > 0 {
      extras.push("sticker".to_owned());
   }
   let mut shown: String = content.chars().take(400).collect();
   if content.chars().count() > 400 {
      shown.push_str("...");
   }
   if !extras.is_empty() {
      if !shown.is_empty() {
         shown.push(' ');
      }
      shown.push_str(&format!("[{}]", extras.join(", ")));
   }
   shown
}

/// The time in a message id, as the local `HH:MM`, with the date ahead of it on another day.
fn time(id: u64) -> String {
   let at = (id >> 22) + DISCORD_EPOCH_MS;
   let local = |ms: u64| (ms / 1000).saturating_add_signed(i64::from(local_offset(ms).unwrap_or(0)));
   let seconds = local(at);
   let clock = format!("{:02}:{:02}", seconds / 3600 % 24, seconds / 60 % 60);
   let day = seconds / 86400;
   if day == local(now()) / 86400 {
      return clock;
   }
   // Days since 1970 to a month and a day, from Howard Hinnant's civil_from_days.
   let shifted = day + 719_468;
   let of_era = shifted % 146_097;
   let year = (of_era - of_era / 1460 + of_era / 36524 - of_era / 146_096) / 365;
   let of_year = of_era - (365 * year + year / 4 - year / 100);
   let turn = (5 * of_year + 2) / 153;
   let month = if turn < 10 { turn + 3 } else { turn - 9 };
   format!("{month:02}/{:02} {clock}", of_year - (153 * turn + 2) / 5 + 1)
}

/// One of Discord's message objects, from a history response or a sent reply.
fn parse_message(value: &Value) -> Option<Message> {
   let author = value.get("author")?;
   let name = ["global_name", "username"]
      .into_iter()
      .find_map(|key| author.get(key)?.text().filter(|name| !name.is_empty()))
      .unwrap_or_default();
   let count = |key: &str| value.get(key).map_or(0, |list| list.items().len());
   Some(Message {
      id: value.get("id")?.unsigned()?,
      author: author.get("id")?.unsigned()?,
      name,
      bot: author.get("bot").and_then(|bot| bot.boolean()) == Some(true),
      text: describe(
         &value
            .get("content")
            .and_then(|content| content.text())
            .unwrap_or_default(),
         count("attachments"),
         count("sticker_items"),
         count("embeds"),
      ),
   })
}

fn created(payload: &Payload) -> Option<(u64, Message)> {
   let message = payload.message()?;
   let author = message.author()?;
   let name = payload
      .json()
      .get("author")
      .and_then(|author| author.get("global_name"))
      .and_then(|name| name.text())
      .filter(|name| !name.is_empty())
      .or_else(|| author.username())
      .unwrap_or_default();
   Some((payload.channel()?, Message {
      id: payload.id()?,
      author: author.id()?,
      name,
      bot: author.bot(),
      text: describe(
         &message.content().unwrap_or_default(),
         message.attachments().len(),
         message.sticker_items().len(),
         message.embeds().len(),
      ),
   }))
}

/// The most recent DMs and group DMs as the client's cache has them, newest first.
async fn read_cache(options: &Options) -> Result<Vec<Conversation>, String> {
   let (from, to) = DM_KEYS;
   let channels = sql(
      format!(
         "SELECT substr(c.k, 22), json_extract(c.v, '$.name'), json_extract(c.v, \
          '$.recipient_ids'), max(CAST(ifnull(json_extract(c.v, '$.last_message_id'), 0) AS \
          INTEGER), CAST(ifnull(json_extract(r.v, '$.last_message_id'), 0) AS INTEGER)) AS \
          newest, CAST(ifnull(json_extract(r.v, '$.ack_message_id'), 0) AS INTEGER) FROM (SELECT \
          k, CAST(v AS TEXT) AS v FROM channels WHERE k > '{from}' AND k < '{to}') c LEFT JOIN \
          (SELECT k, CAST(v AS TEXT) AS v FROM read_states) r ON r.k = substr(c.k, 22) WHERE \
          json_extract(c.v, '$.type') IN (1, 3) ORDER BY newest DESC LIMIT {}",
         options.conversations()
      ),
      Vec::new(),
   )
   .await?;

   let mut recipients = BTreeMap::new();
   let mut found: Vec<Conversation> = channels
      .rows
      .iter()
      .filter_map(|row| {
         let [key, name, people, newest, ack] = row.as_slice() else {
            return None;
         };
         let id = text(key)?.parse().ok()?;
         recipients.insert(id, ids(text(people).unwrap_or_default()).collect::<Vec<_>>());
         Some(Conversation {
            id,
            name: text(name).unwrap_or_default().to_owned(),
            newest: number(newest),
            ack: number(ack),
            last: None,
            messages: Vec::new(),
            requested: 0,
         })
      })
      .collect();
   if found.is_empty() {
      return Ok(found);
   }

   let people: BTreeSet<u64> = recipients.values().flatten().copied().collect();
   let mut names = BTreeMap::new();
   let mut bots = BTreeSet::new();
   if !people.is_empty() {
      let users = sql(
         format!(
            "SELECT k, ifnull(json_extract(CAST(v AS TEXT), '$.global_name'), \
             json_extract(CAST(v AS TEXT), '$.username')), json_extract(CAST(v AS TEXT), \
             '$.bot') FROM users WHERE k IN ({})",
            vec!["?"; people.len()].join(",")
         ),
         people.iter().map(|id| format!("{id:020}")).collect(),
      )
      .await?;
      for row in &users.rows {
         let [key, name, bot] = row.as_slice() else {
            continue;
         };
         let id = number(key);
         names.insert(id, text(name).unwrap_or_default().to_owned());
         if number(bot) == 1 {
            bots.insert(id);
         }
      }
   }
   for conversation in &mut found {
      if conversation.name.is_empty() {
         conversation.name = recipients
            .get(&conversation.id)
            .into_iter()
            .flatten()
            .take(10)
            .map(|id| names.get(id).map_or("Unknown", String::as_str))
            .collect::<Vec<_>>()
            .join(", ");
      }
      if conversation.name.is_empty() {
         "Unknown".clone_into(&mut conversation.name);
      }
   }

   let newest = format!(
      "SELECT * FROM (SELECT k, CAST(v AS TEXT) AS v FROM messages WHERE k > ? AND k < ? ORDER BY \
       k DESC LIMIT {})",
      options.messages()
   );
   let messages = sql(
      format!(
         "SELECT k, json_extract(v, '$.author.id'), ifnull(json_extract(v, \
          '$.author.global_name'), json_extract(v, '$.author.username')), json_extract(v, \
          '$.author.bot'), json_extract(v, '$.content'), json_array_length(v, '$.attachments'), \
          json_array_length(v, '$.sticker_items'), json_array_length(v, '$.embeds') FROM ({})",
         vec![newest; found.len()].join(" UNION ALL ")
      ),
      found
         .iter()
         .flat_map(|conversation| {
            [
               format!("{:020}:", conversation.id),
               format!("{:020};", conversation.id),
            ]
         })
         .collect(),
   )
   .await?;
   for row in &messages.rows {
      let [key, author, name, bot, content, attachments, stickers, embeds] = row.as_slice() else {
         continue;
      };
      let Some((channel, id)) = text(key).and_then(|key| key.split_once(':')) else {
         continue;
      };
      let (Ok(channel), Ok(id)) = (channel.parse::<u64>(), id.parse()) else {
         continue;
      };
      let Some(conversation) = found.iter_mut().find(|found| found.id == channel) else {
         continue;
      };
      let author = number(author);
      let count = |cell| usize::try_from(number(cell)).unwrap_or(0);
      conversation.messages.push(Message {
         id,
         author,
         name: text(name).unwrap_or_default().to_owned(),
         bot: number(bot) == 1 || bots.contains(&author),
         text: describe(
            text(content).unwrap_or_default(),
            count(attachments),
            count(stickers),
            count(embeds),
         ),
      });
   }
   for conversation in &mut found {
      conversation.messages.sort_by_key(|message| message.id);
      if let Some(message) = conversation.messages.last()
         && message.id >= conversation.newest
      {
         conversation.newest = message.id;
         conversation.last = Some(message.last());
      }
   }
   Ok(found)
}

/// Reads the cache anew, keeping what the gateway or a history request told since.
async fn scan() {
   if SCANNING.replace(true) {
      return;
   }
   let found = read_cache(&Options::load()).await;
   SCANNING.set(false);
   match found {
      Ok(found) => {
         STATE.with_borrow_mut(|state| {
            let mut old = std::mem::take(&mut state.conversations);
            for mut conversation in found {
               if let Some(at) = old.iter().position(|old| old.id == conversation.id) {
                  let old = old.swap_remove(at);
                  conversation.requested = old.requested;
                  conversation.ack = conversation.ack.max(old.ack);
                  let ahead = old.newest > conversation.newest
                     || (old.newest == conversation.newest && conversation.last.is_none());
                  if ahead {
                     conversation.newest = old.newest;
                     conversation.last = old.last;
                     conversation.messages = old.messages;
                  }
               }
               if conversation.last.is_none() {
                  conversation.last = state
                     .checked
                     .get(&conversation.id)
                     .filter(|checked| checked.id == conversation.newest)
                     .cloned();
               }
               if let Some(last) = &conversation.last {
                  state.checked.insert(conversation.id, last.clone());
               }
               if state
                  .dismissed
                  .get(&conversation.id)
                  .is_some_and(|&dismissed| dismissed < conversation.key())
               {
                  state.dismissed.remove(&conversation.id);
               }
               state.conversations.push(conversation);
            }
         });
         save_checked();
      },
      Err(err) => warn("reading the cache", &err),
   }
   refresh();
}

async fn history(channel: u64, keep: usize) -> Option<Vec<Message>> {
   let response = get(format!("/channels/{channel}/messages?{HISTORY}"))
      .await
      .inspect_err(|err| warn("loading a DM", err.name()))
      .ok()?;
   if response.status != 200 {
      warn("loading a DM", &response.status.to_string());
      return None;
   }
   let mut messages: Vec<Message> = Value::parse(&response.body)?
      .items()
      .iter()
      .take(keep)
      .filter_map(parse_message)
      .collect();
   messages.reverse();
   Some(messages)
}

/// Whether you replied can only be told from a DM's messages, so the recent DMs the cache does
/// not hold up to date are asked for once, one at a time.
async fn load_missing() {
   if LOADING.replace(true) {
      return;
   }
   let keep = Options::load().messages();
   loop {
      let next = STATE.with_borrow_mut(|state| {
         let me = me();
         let at = state.conversations.iter().position(|conversation| {
            conversation.stale()
               && conversation.requested != conversation.newest
               && (conversation.last.is_none() || state.waiting(conversation, me))
         })?;
         let conversation = &mut state.conversations[at];
         conversation.requested = conversation.newest;
         Some(conversation.id)
      });
      let Some(channel) = next else {
         break;
      };
      if let Some(messages) = history(channel, keep).await {
         STATE.with_borrow_mut(|state| {
            let Some(last) = messages.last().map(Message::last) else {
               return;
            };
            state.checked.insert(channel, last.clone());
            if let Some(conversation) = state.conversation(channel) {
               conversation.newest = conversation.newest.max(last.id);
               conversation.requested = conversation.newest;
               conversation.last = Some(last);
               conversation.messages = messages;
            }
         });
         refresh();
      }
      sleep(LOAD_DELAY_MS).await;
   }
   LOADING.set(false);
   save_checked();
}

/// Adds a message the gateway or a sent reply told of. False for a channel that is not among
/// the recent DMs.
fn add_message(channel: u64, message: Message) -> bool {
   let keep = Options::load().messages();
   let me = me();
   STATE.with_borrow_mut(|state| {
      let Some(conversation) = state.conversation(channel) else {
         return false;
      };
      if message.id <= conversation.newest && !conversation.stale() {
         return true;
      }
      // What the cache held ends before this message, and showing both would hide the gap.
      if conversation.stale() {
         conversation.messages.clear();
      }
      conversation.newest = conversation.newest.max(message.id);
      if message.author == me {
         conversation.ack = message.id;
      }
      let last = message.last();
      conversation.last = Some(last.clone());
      conversation.messages.push(message);
      let extra = conversation.messages.len().saturating_sub(keep);
      conversation.messages.drain(..extra);
      state.checked.insert(channel, last);
      true
   })
}

fn stack(gap: Space, align: Align) -> Stack {
   Stack {
      gap,
      align,
      wrap: false,
   }
}

fn label(value: &str, style: TextStyle) -> Component {
   Component::Text(Text {
      value: value.to_owned(),
      style,
      color: None,
   })
}

fn button(tag: u32, label: &str, style: ButtonStyle) -> Option<Node> {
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
   .ok()
}

fn header_look(count: usize) -> Component {
   Component::Button(Button {
      label:    if count == 0 {
         "Not replied to".to_owned()
      } else {
         format!("Not replied to ({count})")
      },
      icon:     Some(Icon::Mana("ChatNotification".to_owned())),
      style:    ButtonStyle::Icon,
      active:   count > 0,
      disabled: false,
   })
}

fn title(conversation: &Conversation, unread: usize) -> Component {
   let value = if unread == 0 {
      conversation.name.clone()
   } else {
      format!("{} ({unread} unread)", conversation.name)
   };
   label(&value, TextStyle::Heading)
}

fn lines(conversation: &Conversation) -> Option<Node> {
   let lines = Node::create(0, &Component::Column(stack(Space::Xs, Align::Stretch))).ok()?;
   if conversation.messages.is_empty() {
      lines.insert(
         &Node::create(0, &label("Loading messages...", TextStyle::Muted)).ok()?,
         None,
      );
   }
   for message in &conversation.messages {
      let line = format!("{} ({}): {}", message.name, time(message.id), message.text);
      lines.insert(
         &Node::create(0, &label(&line, TextStyle::Body)).ok()?,
         None,
      );
   }
   Some(lines)
}

fn drawn(conversation: &Conversation, unread: usize) -> (u64, usize, usize) {
   (
      conversation.messages.last().map_or(0, |message| message.id),
      conversation.messages.len(),
      unread,
   )
}

fn entry(conversation: &Conversation, tag: u32, draft: &str, me: u64) -> Option<Entry> {
   let unread = conversation.unread(me);
   let column = Node::create(0, &Component::Column(stack(Space::Sm, Align::Stretch))).ok()?;
   let title = Node::create(0, &title(conversation, unread)).ok()?;
   let lines = lines(conversation)?;
   let input = Node::create(
      tag + Part::Reply as u32,
      &Component::Input(Input {
         initial:     draft.to_owned(),
         placeholder: format!("Reply to {}", conversation.name),
         style:       InputStyle::Plain,
         multiline:   false,
      }),
   )
   .ok()?;
   let actions = Node::create(
      0,
      &Component::Row(Stack {
         wrap: true,
         ..stack(Space::Sm, Align::Center)
      }),
   )
   .ok()?;
   for (part, name, style) in [
      (Part::Send, "Send", ButtonStyle::Primary),
      (Part::Open, "Open", ButtonStyle::Secondary),
      (Part::Dismiss, "Dismiss", ButtonStyle::Secondary),
   ] {
      actions.insert(&button(tag + part as u32, name, style)?, None);
   }
   column.insert(&title, None);
   column.insert(&lines, None);
   column.insert(&input, None);
   column.insert(&actions, None);
   column.insert(&Node::create(0, &Component::Divider).ok()?, None);
   Some(Entry {
      column,
      title,
      lines,
      input,
      drawn: drawn(conversation, unread),
   })
}

/// Brings the header button's count and the open page in line with the conversations.
fn refresh() {
   let me = me();
   STATE.with_borrow_mut(|state| {
      let mut waiting: Vec<(u64, u64)> = state
         .conversations
         .iter()
         .filter(|conversation| state.waiting(conversation, me))
         .map(|conversation| (conversation.newest, conversation.id))
         .collect();
      waiting.sort_unstable_by(|a, b| b.cmp(a));
      let tags: Vec<(u64, u32)> = waiting
         .iter()
         .map(|&(_, channel)| (channel, state.slot(channel)))
         .collect();

      if let Some(button) = &mut state.button
         && button.count != tags.len()
      {
         button.count = tags.len();
         let _ = button.node.update(&header_look(tags.len()));
      }

      let State {
         conversations,
         drafts,
         page: Some(page),
         ..
      } = state
      else {
         return;
      };
      let status = match tags.len() {
         0 => "Nobody is waiting on a reply from you.".to_owned(),
         1 => "1 conversation is waiting on a reply from you.".to_owned(),
         many => format!("{many} conversations are waiting on a reply from you."),
      };
      let _ = page.status.update(&label(&status, TextStyle::Muted));

      let gone: Vec<u64> = page
         .entries
         .keys()
         .filter(|channel| tags.iter().all(|(waiting, _)| waiting != *channel))
         .copied()
         .collect();
      for channel in gone {
         if let Some(entry) = page.entries.remove(&channel) {
            page.list.remove(&entry.column);
         }
         drafts.remove(&channel);
      }

      // Backwards, so a new conversation goes in before the next one that is already drawn.
      // The ones drawn keep their place, since moving one would drop the reply being typed.
      let mut after: Option<u64> = None;
      for &(channel, tag) in tags.iter().rev() {
         let Some(conversation) = conversations.iter().find(|found| found.id == channel) else {
            continue;
         };
         if let Some(entry) = page.entries.get_mut(&channel) {
            let unread = conversation.unread(me);
            let now = drawn(conversation, unread);
            if entry.drawn != now
               && let Some(lines) = lines(conversation)
            {
               entry.column.remove(&entry.lines);
               entry.column.insert(&lines, Some(&entry.input));
               let _ = entry.title.update(&title(conversation, unread));
               entry.lines = lines;
               entry.drawn = now;
            }
         } else if let Some(entry) = entry(
            conversation,
            tag,
            drafts.get(&channel).map_or("", String::as_str),
            me,
         ) {
            let before = after
               .and_then(|after| page.entries.get(&after))
               .map(|entry| &entry.column);
            page.list.insert(&entry.column, before);
            page.entries.insert(channel, entry);
         } else {
            continue;
         }
         after = Some(channel);
      }
   });
}

fn build_page() -> Result<Page, String> {
   let root = Node::create(ROOT, &Component::Column(stack(Space::Md, Align::Stretch)))?;
   let status = Node::create(0, &label("Checking your recent DMs...", TextStyle::Muted))?;
   let scroll = Node::create(
      0,
      &Component::Scroll(Scroll {
         max_height: None,
         columns:    1,
      }),
   )?;
   let list = Node::create(0, &Component::Column(stack(Space::Md, Align::Stretch)))?;
   scroll.insert(&list, None);
   root.insert(&status, None);
   root.insert(&scroll, None);
   Ok(Page {
      _mounted: open_page("Not replied to", &root)?,
      status,
      list,
      entries: BTreeMap::new(),
   })
}

async fn open() -> Result<(), String> {
   if STATE.with_borrow(|state| state.page.is_none()) {
      let page = build_page()?;
      STATE.with_borrow_mut(|state| state.page = Some(page));
      refresh();
   }
   scan().await;
   load_missing().await;
   Ok(())
}

fn close() {
   STATE.with_borrow_mut(|state| {
      state.page = None;
      state.drafts.clear();
   });
}

async fn reply(channel: u64, typed: String) {
   let content = typed.trim();
   if content.is_empty() {
      return;
   }
   if content.chars().count() > 2000 {
      toast("That reply is longer than 2000 characters");
      return;
   }
   if !STATE.with_borrow_mut(|state| state.sending.insert(channel)) {
      return;
   }
   // The client's own nonce is a snowflake of the time it sends at.
   let nonce = now().saturating_sub(DISCORD_EPOCH_MS) << 22;
   let sent = send(Write {
      method: WriteMethod::Post,
      path:   format!("/channels/{channel}/messages"),
      body:   Some(format!(
         "{{\"content\":{},\"nonce\":\"{nonce}\",\"tts\":false,\"flags\":0}}",
         content.to_owned().to_json()
      )),
   })
   .await;
   STATE.with_borrow_mut(|state| state.sending.remove(&channel));
   match sent {
      Ok(response) if (200..300).contains(&response.status) => {
         STATE.with_borrow_mut(|state| {
            state.drafts.remove(&channel);
            if let Some(entry) = state.page.as_ref().and_then(|page| page.entries.get(&channel)) {
               entry.input.set_input("");
            }
         });
         if let Some(message) = Value::parse(&response.body)
            .as_ref()
            .and_then(parse_message)
         {
            add_message(channel, message);
         }
         refresh();
      },
      Ok(response) => toast(&format!("Discord refused the reply ({})", response.status)),
      Err(err) => toast(&format!("The reply was not sent: {}", err.name())),
   }
}

async fn dismiss(channel: u64) {
   let read = STATE.with_borrow_mut(|state| {
      let conversation = state.conversation(channel)?;
      let (key, newest) = (conversation.key(), conversation.newest);
      let unread = conversation.ack < newest;
      conversation.ack = newest;
      state.dismissed.insert(channel, key);
      save(DISMISSED_KEY, &state.dismissed);
      unread.then_some(newest)
   });
   refresh();
   if let Some(newest) = read
      && Options::load().mark_read
   {
      let acked = send(Write {
         method: WriteMethod::Post,
         path:   format!("/channels/{channel}/messages/{newest}/ack"),
         body:   Some("{\"token\":null}".to_owned()),
      })
      .await;
      if !acked.is_ok_and(|response| (200..300).contains(&response.status)) {
         warn("marking a DM read", "Discord refused");
      }
   }
}

struct RecentUnreplied;

#[sunbird_sdk::plugin(
   settings: Options,
   grants: [gateway, discord_write],
   description: "A header button that lists the recent DMs you haven't replied to, read or not, with their last few messages, so you can answer each one right there",
   version: "1.0.0",
   author: "binn",
)]
impl Plugin for RecentUnreplied {
   async fn init() -> Result<(), String> {
      let mounted = Node::create(HEADER, &header_look(0))
         .and_then(|node| Ok((mount(Slot::HeaderActions.name(), &node)?, node)));
      let command = register(
         HEADER,
         "unreplied",
         "List the recent DMs you haven't replied to",
         None,
      );
      let filter = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      let subscriptions = [(CREATED, Gateway::MessageCreate), (READY, Gateway::Ready)]
         .into_iter()
         .filter_map(|(tag, event)| {
            subscribe(tag, event.name(), filter)
               .inspect_err(|err| warn(event.name(), err.name()))
               .ok()
         })
         .collect();
      STATE.with_borrow_mut(|state| {
         state.checked = load(CHECKED_KEY);
         state.dismissed = load(DISMISSED_KEY);
         state.subscriptions = subscriptions;
         match mounted {
            Ok((mounted, node)) => {
               state.button = Some(HeaderButton {
                  node,
                  _mounted: mounted,
                  count: 0,
               });
            },
            Err(err) => write(Level::Info, &format!("no header button: {}", err.name())),
         }
         match command {
            Ok(command) => state.command = Some(command),
            Err(err) => write(Level::Info, &format!("no /unreplied: {}", err.name())),
         }
      });
      scan().await;
      Ok(())
   }

   async fn ui_event(tag: u32, event: Event, _place: Place) {
      match (tag, event) {
         (HEADER, Event::Press) => {
            if let Err(err) = open().await {
               toast(&format!("Not replied to: {err}"));
            }
         },
         (ROOT, Event::Dismissed) => close(),
         (ROWS.., event) => {
            let slot = usize::try_from((tag - ROWS) / 4).unwrap_or(usize::MAX);
            let Some(channel) = STATE.with_borrow(|state| state.slots.get(slot).copied()) else {
               return;
            };
            match (Part::of(tag), event) {
               (Part::Reply, Event::Input(typed)) => {
                  STATE.with_borrow_mut(|state| state.drafts.insert(channel, typed));
               },
               (Part::Reply, Event::Submit(typed)) => reply(channel, typed).await,
               (Part::Send, Event::Press) => {
                  let typed = STATE.with_borrow(|state| state.drafts.get(&channel).cloned());
                  reply(channel, typed.unwrap_or_default()).await;
               },
               (Part::Open, Event::Press) => {
                  match open_url(&format!("discord://-/channels/@me/{channel}")) {
                     Ok(()) => close(),
                     Err(err) => toast(&format!("Could not open the DM: {}", err.name())),
                  }
               },
               (Part::Dismiss, Event::Press) => dismiss(channel).await,
               _ => {},
            }
         },
         _ => {},
      }
   }

   async fn command(_tag: u32, _args: String, _place: Place) -> Outcome {
      match open().await {
         Ok(()) => Outcome::None,
         Err(err) => Outcome::Reply(format!("Could not open the list: {err}")),
      }
   }

   async fn gateway_event(tag: u32, payload: &Payload) {
      if tag == READY {
         // The client writes what READY brought to its cache a moment after.
         sleep(5000).await;
         scan().await;
         return;
      }
      if payload.guild().is_some() {
         return;
      }
      let Some((channel, message)) = created(payload) else {
         return;
      };
      if add_message(channel, message) {
         refresh();
      } else {
         // A DM that was not among the recent ones is now the most recent.
         sleep(2000).await;
         scan().await;
      }
   }

   async fn account_switched(_user: u64) {
      STATE.with_borrow_mut(|state| state.conversations.clear());
      scan().await;
   }
}
