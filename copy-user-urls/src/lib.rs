use std::cell::RefCell;

use sunbird::plugin::{
   entities::Message,
   types::Icon,
   ui::{
      Action,
      Choice,
      MenuAction,
      MenuTarget,
      UiError,
      add_menu_action,
      add_message_action,
      copy,
   },
};

// Like Vencord's CopyUserURLs. Desktop has the row in the menu on a person.
// Phones have no such menu, so there the row is in the message menu and
// copies the link of the message's author.

thread_local! {
   static ACTION: RefCell<Option<Action>> = const { RefCell::new(None) };
}

fn copy_url(user: u64) {
   copy(&format!("https://discord.com/users/{user}"));
}

struct CopyUserUrls;

#[sunbird_sdk::plugin(
   grants: [],
   description: "Adds a menu row that copies the link to someone's profile",
   version: "1.0.0",
   author: "castdrian, binn",
)]
impl Plugin for CopyUserUrls {
   async fn init() -> Result<(), String> {
      let row = MenuAction {
         row:         Choice {
            label:  "Copy User URL".to_owned(),
            icon:   Some(Icon::Mana("Link".to_owned())),
            danger: false,
         },
         priority:    0,
         conditional: false,
         children:    Vec::new(),
      };
      let action = match add_menu_action(0, MenuTarget::User, &row) {
         Err(UiError::NotOnThisPlatform) => add_message_action(0, &row),
         placed => placed,
      }
      .map_err(|err| err.name())?;
      ACTION.set(Some(action));
      Ok(())
   }

   async fn menu_action(_tag: u32, _child: Option<u32>, _target: MenuTarget, id: u64) {
      copy_url(id);
   }

   async fn message_action(_tag: u32, _child: Option<u32>, message: &Message) {
      if let Some(author) = message.author().and_then(|author| author.id()) {
         copy_url(author);
      }
   }
}
