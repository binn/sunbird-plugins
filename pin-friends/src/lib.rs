use std::{
   cell::RefCell,
   collections::HashMap,
};

use exports::sunbird::plugin::ui_handler::Event;
use sunbird::plugin::{
   commands::{
      Command,
      Outcome,
      register,
   },
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::now,
   log::{
      Level,
      write,
   },
   storage,
   stores::{
      Cell,
      Rows,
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
      Dialog,
      DialogSize,
      Input,
      InputStyle,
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
      open_dialog,
      open_page,
      toast,
   },
};
use sunbird_sdk::{
   Event as GatewayEvent,
   Slot,
};

// Like Vencord's PinFriendsList, without the sections in the friends list itself, which no
// plugin can add here. The categories are on a page of their own, opened from the header button
// or `/pinned-friends`. Desktop also has the "Pin to Friends List" submenu on a person.

const CATEGORIES_KEY: &str = "categories";
const FRIEND: &str = "1";
/// The most friends the picker lists at once.
const SHOWN: usize = 50;

const MENU: u32 = 0;
const HEADER: u32 = 1;
const COMMAND: u32 = 2;
const PAGE: u32 = 3;
const NEW_NAME: u32 = 4;
const CREATE: u32 = 5;
const DIALOG: u32 = 6;
const DIALOG_NAME: u32 = 7;
const DIALOG_CREATE: u32 = 8;
const DIALOG_CANCEL: u32 = 9;
const SEARCH: u32 = 10;
const BACK: u32 = 11;
const INERT: u32 = 12;
/// The first tag of the rows a page draws, which `State::rows` names.
const ROWS: u32 = 100;

// The shape Vencord's plugin keeps, ids as text.
#[derive(Clone, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Category {
   id:       String,
   name:     String,
   #[json(rename = "userIds")]
   user_ids: Vec<String>,
}

/// What the control tagged `ROWS` plus its index does.
#[derive(Clone)]
enum Row {
   Rename(String),
   Delete(String),
   Add(String),
   Unpin(String),
   Pick(String),
}

enum View {
   Categories,
   /// Picking a friend for the category with this id.
   Picking(String),
}

struct Page {
   _mounted: Mounted,
   scroll:   Node,
   body:     Node,
   /// The picker's friends, under its search box.
   list:     Option<Node>,
   view:     View,
   filter:   String,
}

/// The dialog "New Category..." opens for the person the menu was on.
struct Naming {
   _mounted: Mounted,
   user:     String,
   draft:    String,
}

#[derive(Default)]
struct State {
   categories: Vec<Category>,
   /// Friends by id and name, sorted by name.
   friends:    Vec<(String, String)>,
   /// Names of friends and of everyone pinned.
   names:      HashMap<String, String>,
   menu:       Option<Action>,
   no_menu:    bool,
   page:       Option<Page>,
   naming:     Option<Naming>,
   rows:       Vec<Row>,
   /// What is typed in the page's "New category" box.
   draft:      String,
   held:       Vec<Subscription>,
   header:     Option<(Node, Mounted)>,
   command:    Option<Command>,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::default();
}

impl State {
   fn category_of(&self, user: &str) -> Option<&Category> {
      self
         .categories
         .iter()
         .find(|category| category.user_ids.iter().any(|id| id == user))
   }

   fn name_of(&self, user: &str) -> String {
      self
         .names
         .get(user)
         .cloned()
         .unwrap_or_else(|| format!("user {user}"))
   }

   fn save(&self) {
      if let Err(err) = storage::set(CATEGORIES_KEY, &self.categories.to_json()) {
         write(Level::Warn, &format!("the categories were not saved: {err:?}"));
      }
   }

   fn unpin(&mut self, user: &str) {
      for category in &mut self.categories {
         category.user_ids.retain(|id| id != user);
      }
   }

   /// A friend is in one category at a time.
   fn pin(&mut self, user: &str, category: &str) {
      self.unpin(user);
      if let Some(category) = self.categories.iter_mut().find(|other| other.id == category) {
         category.user_ids.push(user.to_owned());
      }
   }

   fn create(&mut self, name: &str) -> String {
      let mut id = now();
      while self.categories.iter().any(|category| category.id == id.to_string()) {
         id += 1;
      }
      self.categories.push(Category {
         id:       id.to_string(),
         name:     name.to_owned(),
         user_ids: Vec::new(),
      });
      id.to_string()
   }

   fn row(&mut self, row: Row) -> u32 {
      self.rows.push(row);
      ROWS + u32::try_from(self.rows.len() - 1).unwrap_or(0)
   }
}

const fn choice(label: String, danger: bool) -> Choice {
   Choice {
      label,
      icon: None,
      danger,
   }
}

/// The submenu's rows for `user`: every category, then "New Category...". The row of the
/// category `user` is in takes them out of it.
fn children(state: &State, user: Option<&str>) -> Vec<Choice> {
   let current = user.and_then(|user| state.category_of(user)).map(|category| &category.id);
   state
      .categories
      .iter()
      .map(|category| {
         if current == Some(&category.id) {
            choice(format!("Unpin from {}", category.name), true)
         } else {
            choice(category.name.clone(), false)
         }
      })
      .chain([choice("New Category...".to_owned(), false)])
      .collect()
}

/// Adds the menu row anew. The host keeps as many submenu rows as were registered, so it has to
/// be when a category comes or goes.
fn place_menu(state: &mut State) {
   if state.no_menu {
      return;
   }
   state.menu = None;
   let row = MenuAction {
      row:         Choice {
         label:  "Pin to Friends List".to_owned(),
         icon:   Some(Icon::Mana("Pin".to_owned())),
         danger: false,
      },
      priority:    0,
      conditional: true,
      children:    children(state, None),
   };
   match add_menu_action(MENU, MenuTarget::User, &row) {
      Ok(action) => state.menu = Some(action),
      Err(UiError::NotOnThisPlatform) => state.no_menu = true,
      Err(err) => write(Level::Warn, &format!("no menu row: {}", err.name())),
   }
}

fn cell(rows: &Rows, column: &str, row: &[Cell]) -> Option<String> {
   let index = rows.columns.iter().position(|name| name == column)?;
   match row.get(index)? {
      Cell::Text(text) => Some(text.clone()),
      Cell::Integer(value) => Some(value.to_string()),
      Cell::Blob(bytes) => String::from_utf8(bytes.clone()).ok(),
      _ => None,
   }
}

/// The id in a cache key, which may come after an account's id and a colon.
fn plain(key: &str) -> Option<String> {
   let id = key.rsplit(':').next()?;
   (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())).then(|| id.to_owned())
}

fn extract(path: &str) -> String {
   format!("json_extract(CAST(v AS TEXT), '$.{path}')")
}

/// Reads the friends and the names of everyone pinned from the client's cache.
async fn load_people() -> Result<(), String> {
   let relationships = sql(
      format!(
         "SELECT {} AS id, {} AS type FROM relationships",
         extract("user_id"),
         extract("type")
      ),
      Vec::new(),
   )
   .await?;
   let friends: Vec<String> = relationships
      .rows
      .iter()
      .filter(|row| cell(&relationships, "type", row).as_deref() == Some(FRIEND))
      .filter_map(|row| plain(&cell(&relationships, "id", row)?))
      .collect();
   let users = sql(
      format!(
         "SELECT k, {} AS username, {} AS global_name FROM users",
         extract("username"),
         extract("global_name")
      ),
      Vec::new(),
   )
   .await?;
   STATE.with_borrow_mut(|state| {
      let mut names = HashMap::new();
      for row in &users.rows {
         let Some(id) = cell(&users, "k", row).and_then(|key| plain(&key)) else {
            continue;
         };
         if !friends.contains(&id) && state.category_of(&id).is_none() {
            continue;
         }
         let username = cell(&users, "username", row).filter(|name| !name.is_empty());
         let display = cell(&users, "global_name", row).filter(|name| !name.is_empty());
         let name = match (display, username) {
            (Some(display), Some(username)) if display != username => {
               format!("{display} (@{username})")
            },
            (_, Some(username)) => username,
            (Some(display), None) => display,
            (None, None) => continue,
         };
         names.insert(id, name);
      }
      state.names = names;
      state.friends = friends
         .into_iter()
         .map(|id| {
            let name = state.name_of(&id);
            (id, name)
         })
         .collect();
      state.friends.sort_by_key(|(_, name)| name.to_lowercase());
   });
   Ok(())
}

async fn refresh_people() {
   if let Err(err) = load_people().await {
      write(Level::Warn, &format!("the friends were not read: {err}"));
   }
}

const fn stack(gap: Space, align: Align, wrap: bool) -> Stack {
   Stack { gap, align, wrap }
}

fn column() -> Result<Node, UiError> {
   Node::create(INERT, &Component::Column(stack(Space::Sm, Align::Stretch, false)))
}

fn line() -> Result<Node, UiError> {
   Node::create(INERT, &Component::Row(stack(Space::Sm, Align::Center, true)))
}

fn label(value: &str, style: TextStyle) -> Result<Node, UiError> {
   Node::create(
      INERT,
      &Component::Text(Text {
         value: value.to_owned(),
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

fn input(tag: u32, initial: &str, placeholder: &str, style: InputStyle) -> Result<Node, UiError> {
   Node::create(
      tag,
      &Component::Input(Input {
         initial: initial.to_owned(),
         placeholder: placeholder.to_owned(),
         style,
         multiline: false,
      }),
   )
}

/// Every category with its friends, under the box that makes a new one.
fn categories_body(state: &mut State) -> Result<Node, UiError> {
   state.rows.clear();
   let body = column()?;
   let new = line()?;
   new.insert(
      &input(NEW_NAME, &state.draft, "New category", InputStyle::Plain)?,
      None,
   );
   new.insert(&button(CREATE, "Create", ButtonStyle::Primary)?, None);
   body.insert(&new, None);
   if state.categories.is_empty() {
      body.insert(
         &label(
            "No categories yet. Create one, then add friends to it.",
            TextStyle::Muted,
         )?,
         None,
      );
   }
   for category in state.categories.clone() {
      body.insert(&Node::create(INERT, &Component::Divider)?, None);
      let head = line()?;
      let rename = state.row(Row::Rename(category.id.clone()));
      head.insert(
         &input(rename, &category.name, "Category name", InputStyle::Plain)?,
         None,
      );
      let add = state.row(Row::Add(category.id.clone()));
      head.insert(&button(add, "Add friend", ButtonStyle::Secondary)?, None);
      let delete = state.row(Row::Delete(category.id.clone()));
      head.insert(&button(delete, "Delete", ButtonStyle::Danger)?, None);
      body.insert(&head, None);
      if category.user_ids.is_empty() {
         body.insert(&label("Nobody pinned here yet.", TextStyle::Muted)?, None);
      }
      for user in &category.user_ids {
         let friend = line()?;
         friend.insert(&label(&state.name_of(user), TextStyle::Body)?, None);
         let unpin = state.row(Row::Unpin(user.clone()));
         friend.insert(&button(unpin, "Unpin", ButtonStyle::Ghost)?, None);
         body.insert(&friend, None);
      }
   }
   Ok(body)
}

/// The friends matching `filter` that are not in `category` yet, each a button that pins them.
fn friends_list(state: &mut State, category: &str, filter: &str) -> Result<Node, UiError> {
   state.rows.clear();
   let list = column()?;
   let filter = filter.trim().to_lowercase();
   let matching: Vec<(String, String)> = state
      .friends
      .iter()
      .filter(|(id, name)| {
         name.to_lowercase().contains(&filter)
            && state.category_of(id).is_none_or(|other| other.id != category)
      })
      .cloned()
      .collect();
   if matching.is_empty() {
      let empty = if state.friends.is_empty() {
         "No friends were found in Discord's cache."
      } else {
         "No friend to add has that name."
      };
      list.insert(&label(empty, TextStyle::Muted)?, None);
   }
   for (id, name) in matching.iter().take(SHOWN) {
      let text = match state.category_of(id) {
         Some(other) => format!("{name} (in {})", other.name),
         None => name.clone(),
      };
      let pick = state.row(Row::Pick(id.clone()));
      list.insert(&button(pick, &text, ButtonStyle::Secondary)?, None);
   }
   if matching.len() > SHOWN {
      list.insert(
         &label(
            &format!("{} more. Search to narrow them down.", matching.len() - SHOWN),
            TextStyle::Muted,
         )?,
         None,
      );
   }
   Ok(list)
}

fn picker_body(state: &mut State, category: &str) -> Result<(Node, Node), UiError> {
   let body = column()?;
   let head = line()?;
   head.insert(&button(BACK, "Back", ButtonStyle::Secondary)?, None);
   let name = state
      .categories
      .iter()
      .find(|other| other.id == category)
      .map_or("", |category| category.name.as_str());
   head.insert(&label(&format!("Add a friend to {name}"), TextStyle::Heading)?, None);
   body.insert(&head, None);
   body.insert(&input(SEARCH, "", "Search friends", InputStyle::Search)?, None);
   let list = friends_list(state, category, "")?;
   body.insert(&list, None);
   Ok((body, list))
}

/// Draws the open page's view anew.
fn redraw(state: &mut State) {
   let Some(mut page) = state.page.take() else {
      return;
   };
   // A category deleted from under the picker.
   if let View::Picking(category) = &page.view
      && state.categories.iter().all(|other| other.id != *category)
   {
      page.view = View::Categories;
   }
   let drawn = match &page.view {
      View::Categories => categories_body(state).map(|body| (body, None)),
      View::Picking(category) => picker_body(state, category).map(|(body, list)| (body, Some(list))),
   };
   match drawn {
      Ok((body, list)) => {
         page.scroll.remove(&page.body);
         page.scroll.insert(&body, None);
         page.body = body;
         page.list = list;
         page.filter.clear();
      },
      Err(err) => toast(&format!("Pinned Friends: {}", err.name())),
   }
   state.page = Some(page);
}

/// Draws only the picker's friends, so its search box keeps the cursor.
fn redraw_list(state: &mut State) {
   let Some(mut page) = state.page.take() else {
      return;
   };
   if let (View::Picking(category), Some(old)) = (&page.view, &page.list)
      && let Ok(list) = friends_list(state, category, &page.filter)
   {
      page.body.remove(old);
      page.body.insert(&list, None);
      page.list = Some(list);
   }
   state.page = Some(page);
}

fn open(state: &mut State) -> Result<(), UiError> {
   let root = Node::create(PAGE, &Component::Column(stack(Space::Md, Align::Stretch, false)))?;
   let scroll = Node::create(
      INERT,
      &Component::Scroll(Scroll {
         max_height: None,
         columns:    1,
      }),
   )?;
   state.draft.clear();
   let body = categories_body(state)?;
   scroll.insert(&body, None);
   root.insert(&scroll, None);
   state.page = Some(Page {
      _mounted: open_page("Pinned Friends", &root)?,
      scroll,
      body,
      list: None,
      view: View::Categories,
      filter: String::new(),
   });
   Ok(())
}

async fn open_pinned() -> Result<(), UiError> {
   refresh_people().await;
   STATE.with_borrow_mut(open)
}

/// What changed the categories: saves them and shows it everywhere.
fn changed(state: &mut State, count_changed: bool) {
   state.save();
   if count_changed {
      place_menu(state);
   }
   redraw(state);
}

fn create_from_page(state: &mut State) {
   let name = state.draft.trim().to_owned();
   if name.is_empty() {
      toast("Give the category a name first");
      return;
   }
   state.create(&name);
   state.draft.clear();
   changed(state, true);
}

fn open_naming(state: &mut State, user: String) -> Result<(), UiError> {
   let root = Node::create(DIALOG, &Component::Column(stack(Space::Sm, Align::Stretch, false)))?;
   root.insert(&input(DIALOG_NAME, "", "Category name", InputStyle::Plain)?, None);
   let footer = line()?;
   footer.insert(&button(DIALOG_CANCEL, "Cancel", ButtonStyle::Secondary)?, None);
   footer.insert(&button(DIALOG_CREATE, "Create", ButtonStyle::Primary)?, None);
   let mounted = open_dialog(
      &Dialog {
         title:    "New Pinned Category".to_owned(),
         subtitle: Some(format!("{} is pinned to it", state.name_of(&user))),
         size:     DialogSize::Small,
      },
      &root,
      Some(&footer),
   )?;
   state.naming = Some(Naming {
      _mounted: mounted,
      user,
      draft: String::new(),
   });
   Ok(())
}

fn finish_naming(state: &mut State) {
   let Some(naming) = state.naming.as_ref() else {
      return;
   };
   let name = naming.draft.trim().to_owned();
   if name.is_empty() {
      return;
   }
   let user = naming.user.clone();
   state.naming = None;
   let category = state.create(&name);
   state.pin(&user, &category);
   changed(state, true);
   toast(&format!("Pinned to {name}"));
}

async fn delete(category: String) {
   let found = STATE.with_borrow(|state| {
      state
         .categories
         .iter()
         .find(|other| other.id == category)
         .map(|category| (category.name.clone(), category.user_ids.len()))
   });
   let Some((name, pinned)) = found else {
      return;
   };
   if pinned > 0 {
      let picked = choose(
         Some(format!("Delete {name}?")),
         Some(format!("{pinned} pinned in it will be unpinned.")),
         vec![
            choice("Delete".to_owned(), true),
            choice("Cancel".to_owned(), false),
         ],
      )
      .await;
      if picked != Some(0) {
         return;
      }
   }
   STATE.with_borrow_mut(|state| {
      state.categories.retain(|other| other.id != category);
      changed(state, true);
   });
}

async fn row_pressed(row: Row) {
   match row {
      Row::Delete(category) => delete(category).await,
      Row::Add(category) => {
         refresh_people().await;
         STATE.with_borrow_mut(|state| {
            if let Some(page) = state.page.as_mut() {
               page.view = View::Picking(category);
            }
            redraw(state);
         });
      },
      Row::Unpin(user) => {
         STATE.with_borrow_mut(|state| {
            state.unpin(&user);
            changed(state, false);
         });
      },
      Row::Pick(user) => {
         STATE.with_borrow_mut(|state| {
            let Some(View::Picking(category)) = state.page.as_ref().map(|page| &page.view) else {
               return;
            };
            let category = category.clone();
            state.pin(&user, &category);
            if let Some(page) = state.page.as_mut() {
               page.view = View::Categories;
            }
            changed(state, false);
         });
      },
      Row::Rename(_) => {},
   }
}

/// Saves a name as it is typed, without drawing the page anew under the cursor.
fn rename(state: &mut State, category: &str, name: &str) {
   let name = name.trim();
   if name.is_empty() {
      return;
   }
   if let Some(category) = state.categories.iter_mut().find(|other| other.id == category) {
      name.clone_into(&mut category.name);
      state.save();
   }
}

fn header_button() -> Result<(Node, Mounted), UiError> {
   let node = Node::create(
      HEADER,
      &Component::Button(Button {
         label:    "Pinned Friends".to_owned(),
         icon:     Some(Icon::Mana("Pin".to_owned())),
         style:    ButtonStyle::Icon,
         active:   false,
         disabled: false,
      }),
   )?;
   let mounted = mount(Slot::HeaderActions.name(), &node)?;
   Ok((node, mounted))
}

struct PinFriends;

#[sunbird_sdk::plugin(
   grants: [gateway],
   description: "Pin friends into your own categories, on a page of their own. Right click a friend to pin them, or use /pinned-friends",
   version: "1.0.0",
   author: "binn",
)]
impl Plugin for PinFriends {
   async fn init() -> Result<(), String> {
      let categories = storage::get(CATEGORIES_KEY)
         .and_then(|json| Vec::<Category>::parse(&json))
         .unwrap_or_default();
      let header = header_button()
         .inspect_err(|err| write(Level::Warn, &format!("no header button: {}", err.name())))
         .ok();
      let command = register(
         COMMAND,
         "pinned-friends",
         "Open your pinned friends and their categories",
         None,
      )
      .inspect_err(|err| write(Level::Warn, &format!("/pinned-friends was not registered: {err:?}")))
      .ok();
      if header.is_none() && command.is_none() {
         return Err("neither the header button nor /pinned-friends could be added".to_owned());
      }
      let all = || {
         Filter {
            channel: None,
            guild:   None,
            author:  None,
         }
      };
      let held = [
         GatewayEvent::ReadySupplemental,
         GatewayEvent::RelationshipAdd,
         GatewayEvent::RelationshipRemove,
      ]
      .into_iter()
      .filter_map(|event| subscribe(0, event.name(), all()).ok())
      .collect();
      STATE.with_borrow_mut(|state| {
         state.categories = categories;
         state.header = header;
         state.command = command;
         state.held = held;
         place_menu(state);
      });
      refresh_people().await;
      Ok(())
   }

   async fn gateway_event(_tag: u32, _payload: &Payload) {
      refresh_people().await;
   }

   async fn command(_tag: u32, _args: String, _place: Place) -> Outcome {
      match open_pinned().await {
         Ok(()) => Outcome::None,
         Err(err) => Outcome::Reply(format!("The page did not open: {}", err.name())),
      }
   }

   fn menu_action_visible(_tag: u32, _target: MenuTarget, id: u64) -> bool {
      let user = id.to_string();
      STATE.with_borrow(|state| {
         // Without the cache there is no telling who is a friend, so the row shows for everyone.
         state.friends.is_empty()
            || state.category_of(&user).is_some()
            || state.friends.iter().any(|(friend, _)| *friend == user)
      })
   }

   fn menu_children(_tag: u32, _target: MenuTarget, id: u64) -> Vec<Choice> {
      STATE.with_borrow(|state| children(state, Some(&id.to_string())))
   }

   async fn menu_action(_tag: u32, child: Option<u32>, _target: MenuTarget, id: u64) {
      let user = id.to_string();
      let Some(child) = child.and_then(|child| usize::try_from(child).ok()) else {
         if let Err(err) = open_pinned().await {
            toast(&format!("Pinned Friends: {}", err.name()));
         }
         return;
      };
      STATE.with_borrow_mut(|state| {
         let Some(category) = state.categories.get(child).cloned() else {
            if child == state.categories.len()
               && let Err(err) = open_naming(state, user)
            {
               toast(&format!("Pinned Friends: {}", err.name()));
            }
            return;
         };
         if category.user_ids.contains(&user) {
            state.unpin(&user);
            toast(&format!("Unpinned from {}", category.name));
         } else {
            state.pin(&user, &category.id);
            toast(&format!("Pinned to {}", category.name));
         }
         changed(state, false);
      });
   }

   async fn ui_event(tag: u32, event: Event, _place: Place) {
      match (tag, event) {
         (HEADER, Event::Press) => {
            if let Err(err) = open_pinned().await {
               toast(&format!("Pinned Friends: {}", err.name()));
            }
         },
         (PAGE, Event::Dismissed) => {
            STATE.with_borrow_mut(|state| {
               state.page = None;
               state.rows.clear();
               // Renames are saved as they are typed, and reach the menu's own rows here.
               place_menu(state);
            });
         },
         (NEW_NAME, Event::Input(text)) => STATE.with_borrow_mut(|state| state.draft = text),
         (NEW_NAME, Event::Submit(text)) => {
            STATE.with_borrow_mut(|state| {
               state.draft = text;
               create_from_page(state);
            });
         },
         (CREATE, Event::Press) => STATE.with_borrow_mut(create_from_page),
         (BACK, Event::Press) => {
            STATE.with_borrow_mut(|state| {
               if let Some(page) = state.page.as_mut() {
                  page.view = View::Categories;
               }
               redraw(state);
            });
         },
         (SEARCH, Event::Input(text) | Event::Submit(text)) => {
            STATE.with_borrow_mut(|state| {
               if let Some(page) = state.page.as_mut() {
                  page.filter = text;
               }
               redraw_list(state);
            });
         },
         (DIALOG_NAME, Event::Input(text)) => {
            STATE.with_borrow_mut(|state| {
               if let Some(naming) = state.naming.as_mut() {
                  naming.draft = text;
               }
            });
         },
         (DIALOG_NAME, Event::Submit(text)) => {
            STATE.with_borrow_mut(|state| {
               if let Some(naming) = state.naming.as_mut() {
                  naming.draft = text;
               }
               finish_naming(state);
            });
         },
         (DIALOG_CREATE, Event::Press) => STATE.with_borrow_mut(finish_naming),
         (DIALOG_CANCEL, Event::Press) | (DIALOG, Event::Dismissed) => {
            STATE.with_borrow_mut(|state| state.naming = None);
         },
         (tag, event) if tag >= ROWS => {
            let row = STATE.with_borrow(|state| {
               state.rows.get(usize::try_from(tag - ROWS).ok()?).cloned()
            });
            match (row, event) {
               (Some(Row::Rename(category)), Event::Input(text) | Event::Submit(text)) => {
                  STATE.with_borrow_mut(|state| rename(state, &category, &text));
               },
               (Some(row), Event::Press) => row_pressed(row).await,
               _ => {},
            }
         },
         _ => {},
      }
   }
}
