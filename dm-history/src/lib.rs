use std::{
   cell::RefCell,
   collections::HashMap,
};

use exports::sunbird::plugin::ui_handler::Event as UiEvent;
use sunbird::plugin::{
   commands::{
      Command,
      Outcome,
      register,
   },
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
      now,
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
      Mounted,
      Node,
      Space,
      Stack,
      Text,
      TextStyle,
      UiError,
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

// Like Vencord's DmHistory. Sunbird cannot draw rows in the DM list, so the
// closed DMs are on a page of their own, opened from a header button or
// `/closed-dms`, and each one knows when it was closed.

const DM: u64 = 1;

const READY: u32 = 0;
const CREATED: u32 = 1;
const DELETED: u32 = 2;

const HEADER: u32 = 0;
const PAGE_ROOT: u32 = 1;
/// A row's Open button is tagged `ROWS` plus twice its place on the page, and
/// its Forget button one more.
const ROWS: u32 = 2;

const BOX: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path fill="#000" d="M3 4h18v4H3V4Zm1 6h16v9a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1v-9Zm5 3v2h6v-2H9Z"/></svg>"##;

const DMS_QUERY: &str = "SELECT k, json_extract(CAST(v AS TEXT), '$.recipient_ids[0]') FROM \
                         channels WHERE json_extract(CAST(v AS TEXT), '$.type') = 1";
const USERS_QUERY: &str = "SELECT k, json_extract(CAST(v AS TEXT), '$.global_name'), \
                           json_extract(CAST(v AS TEXT), '$.username') FROM users";

#[derive(Clone, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Dm {
   channel: u64,
   user:    u64,
   name:    String,
   /// When it was closed, in milliseconds since the Unix epoch. 0 while it is
   /// open.
   #[json(default)]
   closed:  u64,
}

/// A DM as an event or the client's cache shows it.
struct Seen {
   channel: u64,
   user:    u64,
   name:    Option<String>,
}

#[derive(Default)]
struct State {
   /// The storage key `dms` came from, one per account.
   key: String,
   dms: Vec<Dm>,
}

struct Page {
   list:     Node,
   /// The channel and row node of each row, by its place on the page.
   rows:     Vec<(u64, Node)>,
   _mounted: Mounted,
}

struct Held {
   _subscriptions: Vec<Subscription>,
   _command:       Option<Command>,
   _header:        Option<Mounted>,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::default();
   static PAGE: RefCell<Option<Page>> = const { RefCell::new(None) };
   static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
}

/// Runs `change` on the signed-in account's DMs and saves them when it says
/// they changed.
fn with_dms<R>(change: impl FnOnce(&mut Vec<Dm>) -> (bool, R)) -> R {
   let key = current_user().map_or_else(|| "dms".to_owned(), |me| format!("dms-{me}"));
   STATE.with_borrow_mut(|state| {
      if state.key != key {
         state.dms = storage::get(&key)
            .and_then(|json| Vec::<Dm>::parse(&json))
            .unwrap_or_default();
         state.key = key;
      }
      let (changed, result) = change(&mut state.dms);
      if changed && let Err(err) = storage::set(&state.key, &state.dms.to_json()) {
         write(
            Level::Warn,
            &format!("the DMs were not saved: {}", err.name()),
         );
      }
      result
   })
}

/// Remembers `seen` as an open DM. True when that changed anything.
fn remember(dms: &mut Vec<Dm>, seen: Seen) -> bool {
   let Some(known) = dms.iter_mut().find(|dm| dm.channel == seen.channel) else {
      dms.push(Dm {
         channel: seen.channel,
         user:    seen.user,
         name:    seen.name.unwrap_or_else(|| format!("User {}", seen.user)),
         closed:  0,
      });
      return true;
   };
   let name = seen.name.unwrap_or_else(|| known.name.clone());
   if known.closed == 0 && known.user == seen.user && known.name == name {
      return false;
   }
   known.closed = 0;
   known.user = seen.user;
   known.name = name;
   true
}

fn user_name(user: &Value) -> Option<String> {
   ["global_name", "username"]
      .into_iter()
      .find_map(|key| user.get(key)?.text().filter(|name| !name.is_empty()))
}

/// The DM a channel event carries, if its channel is one.
fn seen_in(json: &Value) -> Option<Seen> {
   if json.get("type")?.unsigned()? != DM {
      return None;
   }
   let channel = json.get("id")?.unsigned()?;
   let recipient = json
      .get("recipients")
      .and_then(|users| users.items().into_iter().next());
   let (user, name) = match recipient {
      Some(user) => (user.get("id")?.unsigned()?, user_name(&user)),
      None => {
         let ids = json.get("recipient_ids")?.items();
         (ids.first()?.unsigned()?, None)
      },
   };
   Some(Seen {
      channel,
      user,
      name,
   })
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

/// The open DMs in the client's cache.
async fn open_dms() -> Result<Vec<Seen>, String> {
   let channels = sql(DMS_QUERY.to_owned(), Vec::new()).await?;
   let mut names: HashMap<u64, String> = HashMap::new();
   match sql(USERS_QUERY.to_owned(), Vec::new()).await {
      Ok(users) => {
         for row in &users.rows {
            let name = row
               .get(1)
               .and_then(cell_text)
               .or_else(|| row.get(2).and_then(cell_text));
            if let (Some(id), Some(name)) = (row.first().and_then(cell_id), name) {
               names.insert(id, name);
            }
         }
      },
      Err(err) => write(Level::Warn, &format!("could not read the users: {err}")),
   }
   Ok(channels
      .rows
      .iter()
      .filter_map(|row| {
         let user = row.get(1).and_then(cell_id)?;
         Some(Seen {
            channel: row.first().and_then(cell_id)?,
            user,
            name: names.remove(&user),
         })
      })
      .collect())
}

/// Takes the cache as the DMs that are open: remembers them, and marks the
/// remembered ones it lacks as closed, which catches DMs closed on another
/// device or while the plugin was off.
async fn sync() {
   let open = match open_dms().await {
      Ok(open) => open,
      Err(err) => {
         write(Level::Warn, &format!("could not read the open DMs: {err}"));
         return;
      },
   };
   // A cache that is not filled yet looks the same as no open DMs, so it closes
   // nothing.
   if open.is_empty() {
      return;
   }
   let at = now();
   with_dms(|dms| {
      let mut changed = false;
      for dm in dms.iter_mut() {
         if dm.closed == 0 && open.iter().all(|seen| seen.channel != dm.channel) {
            dm.closed = at;
            changed = true;
         }
      }
      for seen in open {
         changed |= remember(dms, seen);
      }
      (changed, ())
   });
}

fn created(json: &Value) {
   if let Some(seen) = seen_in(json) {
      with_dms(|dms| (remember(dms, seen), ()));
   }
}

fn deleted(json: &Value) {
   let Some(channel) = json.get("id").and_then(|id| id.unsigned()) else {
      return;
   };
   let seen = seen_in(json);
   with_dms(|dms| {
      if let Some(seen) = seen {
         remember(dms, seen);
      }
      let Some(dm) = dms.iter_mut().find(|dm| dm.channel == channel) else {
         return (false, ());
      };
      dm.closed = now();
      (true, ())
   });
}

/// The closed DMs, the one closed last first.
fn closed_dms() -> Vec<Dm> {
   with_dms(|dms| {
      let mut closed: Vec<Dm> = dms.iter().filter(|dm| dm.closed != 0).cloned().collect();
      closed.sort_by_key(|dm| std::cmp::Reverse(dm.closed));
      (false, closed)
   })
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

fn stack(gap: Space, align: Align) -> Stack {
   Stack {
      gap,
      align,
      wrap: false,
   }
}

fn text(value: String, style: TextStyle) -> Result<Node, UiError> {
   Node::create(
      0,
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

fn row(index: u32, dm: &Dm) -> Result<Node, UiError> {
   let row = Node::create(0, &Component::Row(stack(Space::Md, Align::Center)))?;
   row.insert(&text(dm.name.clone(), TextStyle::Body)?, None);
   row.insert(
      &text(format!("closed {}", ago(dm.closed)), TextStyle::Muted)?,
      None,
   );
   row.insert(
      &button(ROWS + index * 2, "Open", ButtonStyle::Secondary)?,
      None,
   );
   row.insert(
      &button(ROWS + index * 2 + 1, "Forget", ButtonStyle::Danger)?,
      None,
   );
   Ok(row)
}

fn show() -> Result<(), UiError> {
   let root = Node::create(
      PAGE_ROOT,
      &Component::Column(stack(Space::Md, Align::Stretch)),
   )?;
   let list = Node::create(0, &Component::Column(stack(Space::Sm, Align::Stretch)))?;
   let closed = closed_dms();
   let hint = if closed.is_empty() {
      "No closed DMs yet. DMs you close show up here, as long as they were open while this plugin \
       was on."
   } else {
      "Open brings a DM back to your DM list. Forget removes it from this page."
   };
   root.insert(&text(hint.to_owned(), TextStyle::Muted)?, None);
   root.insert(&list, None);
   let mut rows = Vec::with_capacity(closed.len());
   for (index, dm) in (0..).zip(&closed) {
      let row = row(index, dm)?;
      list.insert(&row, None);
      rows.push((dm.channel, row));
   }
   let mounted = open_page("Closed DMs", &root)?;
   PAGE.set(Some(Page {
      list,
      rows,
      _mounted: mounted,
   }));
   Ok(())
}

fn forget(index: usize) {
   let channel = PAGE.with_borrow(|page| {
      let page = page.as_ref()?;
      let (channel, row) = page.rows.get(index)?;
      page.list.remove(row);
      Some(*channel)
   });
   if let Some(channel) = channel {
      with_dms(|dms| {
         let before = dms.len();
         dms.retain(|dm| dm.channel != channel);
         (dms.len() != before, ())
      });
   }
}

async fn reopen(index: usize) {
   let channel = PAGE.with_borrow(|page| Some(page.as_ref()?.rows.get(index)?.0));
   let user = with_dms(|dms| {
      let user = dms
         .iter()
         .find(|dm| Some(dm.channel) == channel)
         .map(|dm| dm.user);
      (false, user)
   });
   let Some(user) = user else {
      return;
   };
   let request = Write {
      method: WriteMethod::Post,
      path:   "/users/@me/channels".to_owned(),
      body:   Some(format!(r#"{{"recipients":["{user}"]}}"#)),
   };
   let response = match send(request).await {
      Ok(response) if (200..300).contains(&response.status) => response,
      Ok(response) => {
         toast(&format!("Could not reopen the DM ({})", response.status));
         return;
      },
      Err(err) => {
         toast(&format!("Could not reopen the DM: {}", err.name()));
         return;
      },
   };
   PAGE.set(None);
   with_dms(|dms| {
      let mut changed = false;
      for dm in dms
         .iter_mut()
         .filter(|dm| dm.user == user && dm.closed != 0)
      {
         dm.closed = 0;
         changed = true;
      }
      (changed, ())
   });
   let opened = Value::parse(&response.body)
      .and_then(|body| body.get("id")?.unsigned())
      .is_some_and(|id| open_url(&format!("discord://-/channels/@me/{id}")).is_ok());
   if !opened {
      toast("The DM is back in your DM list");
   }
}

struct DmHistory;

#[sunbird_sdk::plugin(
   grants: [gateway, discord_write],
   description: "Remembers every DM you've had open and lists the closed ones on a page, where you can open them again",
   version: "1.0.0",
   author: "binn",
)]
impl Plugin for DmHistory {
   async fn init() -> Result<(), String> {
      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      let events = [
         (READY, Event::Ready),
         (READY, Event::ReadySupplemental),
         (CREATED, Event::ChannelCreate),
         (DELETED, Event::ChannelDelete),
      ];
      let mut subscriptions = Vec::new();
      for (tag, event) in events {
         match subscribe(tag, event.name(), all) {
            Ok(subscription) => subscriptions.push(subscription),
            Err(err) => write(Level::Warn, &format!("no {}: {}", event.name(), err.name())),
         }
      }
      let command = register(0, "closed-dms", "Show the DMs you closed", None)
         .inspect_err(|err| write(Level::Warn, &format!("no /closed-dms: {}", err.name())))
         .ok();
      let header = Node::create(
         HEADER,
         &Component::Button(Button {
            label:    "Closed DMs".to_owned(),
            icon:     Some(Icon::Svg(BOX.to_owned())),
            style:    ButtonStyle::Icon,
            active:   false,
            disabled: false,
         }),
      )
      .and_then(|node| mount(Slot::HeaderActions.name(), &node))
      .inspect_err(|err| write(Level::Info, &format!("no header button: {}", err.name())))
      .ok();
      HELD.set(Some(Held {
         _subscriptions: subscriptions,
         _command:       command,
         _header:        header,
      }));
      sync().await;
      Ok(())
   }

   async fn gateway_event(tag: u32, payload: &Payload) {
      match tag {
         READY => sync().await,
         CREATED => created(&payload.json()),
         DELETED => deleted(&payload.json()),
         _ => {},
      }
   }

   async fn account_switched(_user: u64) {
      PAGE.set(None);
      sync().await;
   }

   async fn command(_tag: u32, _args: String, _place: Place) -> Outcome {
      match show() {
         Ok(()) => Outcome::None,
         Err(_) => {
            let closed = closed_dms();
            if closed.is_empty() {
               return Outcome::Reply("No closed DMs yet.".to_owned());
            }
            let lines: Vec<String> = closed
               .iter()
               .map(|dm| format!("<@{}> ({}), closed {}", dm.user, dm.name, ago(dm.closed)))
               .collect();
            Outcome::Reply(lines.join("\n"))
         },
      }
   }

   async fn ui_event(tag: u32, event: UiEvent, _place: Place) {
      match (tag, event) {
         (PAGE_ROOT, UiEvent::Dismissed) => PAGE.set(None),
         (HEADER, UiEvent::Press) => {
            if let Err(err) = show() {
               toast(&format!("Closed DMs: {}", err.name()));
            }
         },
         (ROWS.., UiEvent::Press) => {
            let index = ((tag - ROWS) / 2) as usize;
            if (tag - ROWS).is_multiple_of(2) {
               reopen(index).await;
            } else {
               forget(index);
            }
         },
         _ => {},
      }
   }
}
