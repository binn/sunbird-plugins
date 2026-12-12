use std::{
   cell::RefCell,
   collections::{
      HashMap,
      HashSet,
   },
};

use exports::sunbird::plugin::discord_write_handler::RequestVerdict;
use sunbird::plugin::{
   discord::{
      Endpoint,
      Interceptor,
      Method,
      Pattern,
      Request,
      Route,
      get,
   },
   discord_write::{
      Write,
      WriteMethod,
      intercept_requests,
      send,
   },
   entities::Body,
   gateway::{
      Filter,
      Payload,
      Subscription,
      subscribe,
   },
   host::{
      defer,
      sleep,
   },
   json::{
      Kind,
      Value,
   },
   log::{
      Level,
      write,
   },
   rewrite::enqueue,
   ui::{
      Choice,
      choose,
      toast,
   },
};
use sunbird_sdk::Event;

// Like Vencord's FakeBlock. There is no Shift to hold here, so Remove Friend
// and Block are stopped before they leave and a dialog asks whether to fake
// them or send them. A fake shows the person as unfriended or blocked on this
// client for 10 minutes, then puts back what they really are.

const PREFIX: &str = "/users/@me/relationships/";
const FAKE_MS: u32 = 10 * 60 * 1000;
const FRIEND: u64 = 1;
const BLOCKED: u64 = 2;
const BLOCK_BODY: &str = r#"{"type":2}"#;

/// A relationship as Discord has it: its type and its whole JSON, user included.
#[derive(Clone)]
struct Real {
   kind: u64,
   json: String,
}

struct Fake {
   /// What the person really is, or nothing for a stranger.
   real:  Option<Real>,
   /// Which start of the 10 minutes this is, so an older timer leaves it alone.
   round: u64,
}

#[derive(Default)]
struct State {
   /// Every real relationship by user, or nothing until they were read.
   known:   Option<HashMap<u64, Real>>,
   fakes:   HashMap<u64, Fake>,
   /// The body of a stopped block request, to send as it was.
   bodies:  HashMap<u64, String>,
   /// People a dialog is open for.
   asking:  HashSet<u64>,
   /// Requests of our own that must go through, as whether it blocks and whom.
   passing: HashSet<(bool, u64)>,
   rounds:  u64,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::default();
   static SUBSCRIPTIONS: RefCell<Vec<Subscription>> = const { RefCell::new(Vec::new()) };
   static INTERCEPTORS: RefCell<Vec<Interceptor>> = const { RefCell::new(Vec::new()) };
}

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Tag)]
enum Hook {
   Delete,
   Put,
   Unfriend,
   Block,
   Restore,
   Added,
   Updated,
   Removed,
   Ready,
}

/// The person a request to `/users/@me/relationships/{id}` is about. Longer paths, like the
/// one that ignores someone, are not ours.
fn target(path: &str) -> Option<u64> {
   path.split('?').next()?.strip_prefix(PREFIX)?.parse().ok()
}

fn relationships(body: &str) -> Option<HashMap<u64, Real>> {
   let list = Value::parse(body)?;
   if list.kind() != Kind::Array {
      return None;
   }
   Some(
      list
         .items()
         .iter()
         .filter_map(|entry| {
            Some((entry.get("id")?.unsigned()?, Real {
               kind: entry.get("type")?.unsigned()?,
               json: entry.to_text(),
            }))
         })
         .collect(),
   )
}

async fn load() {
   let known = match get("/users/@me/relationships".to_owned()).await {
      Ok(response) if (200..300).contains(&response.status) => relationships(&response.body),
      _ => None,
   };
   if known.is_none() {
      write(Level::Warn, "the relationships could not be read");
   }
   STATE.with_borrow_mut(|state| state.known = known);
}

/// What `user` really is, whatever is shown. The outer `None` is not knowing.
fn real_of(user: u64) -> Option<Option<Real>> {
   STATE.with_borrow(|state| {
      match state.fakes.get(&user) {
         Some(fake) => Some(fake.real.clone()),
         None => Some(state.known.as_ref()?.get(&user).cloned()),
      }
   })
}

fn name_of(real: Option<&Real>) -> String {
   real
      .and_then(|real| Value::parse(&real.json)?.get("user"))
      .and_then(|user| {
         user
            .get("global_name")
            .and_then(|name| name.text())
            .or_else(|| user.get("username")?.text())
      })
      .unwrap_or_else(|| "this person".to_owned())
}

fn removed(user: u64, kind: u64) -> String {
   format!(r#"{{"id":"{user}","type":{kind},"nickname":null}}"#)
}

/// The RELATIONSHIP_ADD that shows `user` as blocked.
async fn blocked(user: u64, real: Option<&Real>) -> Option<String> {
   let entry = match real {
      Some(real) => Value::parse(&real.json)?,
      None => {
         let response = get(format!("/users/{user}")).await.ok()?;
         if !(200..300).contains(&response.status) {
            return None;
         }
         Value::parse(&format!(
            r#"{{"id":"{user}","nickname":null,"user":{}}}"#,
            response.body
         ))?
      },
   };
   entry.set("type", &BLOCKED.to_string());
   entry.set("should_notify", "false");
   Some(entry.to_text())
}

/// Ends `user`'s fake and shows what they really are.
fn restore(user: u64) {
   let Some(fake) = STATE.with_borrow_mut(|state| state.fakes.remove(&user)) else {
      return;
   };
   let queued = match fake.real {
      Some(real) => {
         let Some(entry) = Value::parse(&real.json) else {
            return;
         };
         entry.set("should_notify", "false");
         enqueue(Event::RelationshipAdd.name(), &entry.to_text())
      },
      // Only a fake block shows a stranger as anything.
      None => enqueue(Event::RelationshipRemove.name(), &removed(user, BLOCKED)),
   };
   if let Err(err) = queued {
      write(Level::Warn, &format!("{user} was not restored: {err:?}"));
   }
}

async fn fake(user: u64, block: bool) {
   let Some(real) = real_of(user) else {
      toast("FakeBlock could not read your relationships, so nothing was done");
      return;
   };
   let (event, json) = if block {
      (Event::RelationshipAdd, blocked(user, real.as_ref()).await)
   } else {
      (Event::RelationshipRemove, Some(removed(user, FRIEND)))
   };
   if json.is_none_or(|json| enqueue(event.name(), &json).is_err()) {
      toast("FakeBlock could not fake it, so nothing was done");
      return;
   }
   let round = STATE.with_borrow_mut(|state| {
      state.rounds += 1;
      let round = state.rounds;
      // A fake over a fake keeps the real relationship saved first.
      state.fakes.entry(user).or_insert(Fake { real, round }).round = round;
      round
   });
   toast(if block { "Fake blocked for 10 minutes" } else { "Fake unfriended for 10 minutes" });
   sleep(FAKE_MS).await;
   if STATE.with_borrow(|state| state.fakes.get(&user).is_some_and(|fake| fake.round == round)) {
      restore(user);
   }
}

async fn really(user: u64, block: bool, body: Option<String>) {
   restore(user);
   STATE.with_borrow_mut(|state| state.passing.insert((block, user)));
   let sent = send(Write {
      method: if block { WriteMethod::Put } else { WriteMethod::Delete },
      path:   format!("{PREFIX}{user}"),
      body:   block.then(|| body.unwrap_or_else(|| BLOCK_BODY.to_owned())),
   })
   .await;
   STATE.with_borrow_mut(|state| state.passing.remove(&(block, user)));
   match sent {
      Ok(response) if (200..300).contains(&response.status) => {},
      Ok(response) => toast(&format!("Discord refused it (HTTP {})", response.status)),
      Err(err) => toast(&format!("It could not be sent: {err:?}")),
   }
}

/// Whether to fake (0) or send (1) the unfriend or block of `user` that was just stopped.
async fn pick(user: u64, block: bool) -> Option<u32> {
   if STATE.with_borrow(|state| state.known.is_none()) {
      load().await;
   }
   let real = real_of(user);
   if !block {
      match &real {
         None => {
            toast("FakeBlock could not read your relationships, so nothing was sent. Try again");
            return None;
         },
         // Stopped only for not knowing what it was: an unblock or a cancelled request.
         Some(real) if real.as_ref().is_none_or(|real| real.kind != FRIEND) => return Some(1),
         Some(_) => {},
      }
   }
   let name = name_of(real.flatten().as_ref());
   let (title, shown, verb) = if block {
      (format!("Block {name}?"), "blocked", "block")
   } else {
      (format!("Remove {name}?"), "unfriended", "unfriend")
   };
   let option = |label: &str, danger| {
      Choice {
         label: label.to_owned(),
         icon: None,
         danger,
      }
   };
   choose(
      Some(title),
      Some(format!(
         "Fake it shows them as {shown} here for 10 minutes and sends nothing. Really do it \
          sends the {verb} to Discord."
      )),
      vec![option("Fake it", false), option("Really do it", true)],
   )
   .await
}

struct FakeBlock;

#[sunbird_sdk::plugin(
   tags: Hook,
   grants: [rewrite, discord_write],
   description: "Unfriending or blocking someone asks first, and can be faked: they just show as unfriended or blocked on your client for 10 minutes",
   version: "1.0.0",
   author: "binn",
)]
impl Plugin for FakeBlock {
   async fn init() -> Result<(), String> {
      let all = Filter {
         channel: None,
         guild:   None,
         author:  None,
      };
      // Without these the saved relationships go stale and a real unfriend could pass as
      // something else, so failing here is the safe answer.
      let subscriptions = vec![
         subscribe(Hook::Added.into(), Event::RelationshipAdd.name(), all)?,
         subscribe(Hook::Updated.into(), Event::RelationshipUpdate.name(), all)?,
         subscribe(Hook::Removed.into(), Event::RelationshipRemove.name(), all)?,
         subscribe(Hook::Ready.into(), Event::Ready.name(), all)?,
      ];
      SUBSCRIPTIONS.set(subscriptions);
      let interceptors = [(Hook::Delete, Method::Delete), (Hook::Put, Method::Put)]
         .into_iter()
         .map(|(tag, method)| {
            intercept_requests(tag.into(), &Route {
               method:   Some(method),
               endpoint: Endpoint::Path(Pattern {
                  prefix: PREFIX.to_owned(),
                  suffix: None,
               }),
            })
         })
         .collect();
      INTERCEPTORS.set(interceptors);
      load().await;
      Ok(())
   }

   fn discord_request(tag: Hook, request: Request, body: &Body) -> RequestVerdict {
      let Some(user) = target(&request.path) else {
         return RequestVerdict::Keep;
      };
      let put = tag == Hook::Put;
      let block = put
         && body
            .json()
            .and_then(|json| json.get("type")?.unsigned())
            .is_some_and(|kind| kind == BLOCKED);
      let sent = if block { body.text() } else { None };
      STATE.with_borrow_mut(|state| {
         if state.passing.contains(&(put, user)) {
            return RequestVerdict::Keep;
         }
         let next = if block {
            Hook::Block
         } else if state.fakes.contains_key(&user) {
            // Undoing what is shown, like Unblock on a fake block, ends the fake.
            Hook::Restore
         } else if !put
            && state
               .known
               .as_ref()
               .is_none_or(|known| known.get(&user).is_some_and(|real| real.kind == FRIEND))
         {
            Hook::Unfriend
         } else {
            return RequestVerdict::Keep;
         };
         if let Some(sent) = sent {
            state.bodies.insert(user, sent);
         }
         if next == Hook::Restore || state.asking.insert(user) {
            defer(next.into(), user);
         }
         RequestVerdict::Drop
      })
   }

   async fn deferred(tag: Hook, user: u64) {
      let block = match tag {
         Hook::Restore => return restore(user),
         Hook::Unfriend => false,
         Hook::Block => true,
         _ => return,
      };
      let picked = pick(user, block).await;
      let body = STATE.with_borrow_mut(|state| {
         state.asking.remove(&user);
         state.bodies.remove(&user)
      });
      match picked {
         Some(0) => fake(user, block).await,
         Some(1) => really(user, block, body).await,
         _ => {},
      }
   }

   async fn gateway_event(tag: Hook, payload: &Payload) {
      if tag == Hook::Ready {
         // Discord reloads the real relationships here, so every fake is already gone.
         STATE.with_borrow_mut(|state| state.fakes.clear());
         return load().await;
      }
      let json = payload.json();
      let Some(user) = json.get("id").and_then(|id| id.unsigned()) else {
         return;
      };
      let real = match tag {
         Hook::Added => {
            json.get("type").and_then(|kind| kind.unsigned()).map(|kind| {
               Real {
                  kind,
                  json: json.to_text(),
               }
            })
         },
         Hook::Updated => {
            let merged = real_of(user).flatten().and_then(|old| {
               let entry = Value::parse(&old.json)?;
               for (key, value) in json.entries() {
                  entry.set(&key, &value.to_text());
               }
               Some(Real {
                  kind: entry.get("type")?.unsigned()?,
                  json: entry.to_text(),
               })
            });
            if merged.is_none() {
               return;
            }
            merged
         },
         _ => None,
      };
      STATE.with_borrow_mut(|state| {
         if let Some(fake) = state.fakes.get_mut(&user) {
            fake.real.clone_from(&real);
         }
         if let Some(known) = &mut state.known {
            match real {
               Some(real) => known.insert(user, real),
               None => known.remove(&user),
            };
         }
      });
   }

   async fn account_switched(_user: u64) {
      STATE.with_borrow_mut(|state| {
         state.fakes.clear();
         state.known = None;
      });
      load().await;
   }
}
