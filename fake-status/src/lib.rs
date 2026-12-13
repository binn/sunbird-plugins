use std::cell::RefCell;

use exports::sunbird::plugin::gateway_send_handler::Verdict;
use sunbird::plugin::{
   gateway_send::{
      SendHook,
      intercept,
   },
   json::Value,
};
use sunbird_sdk::SendOp;

// Like the Vencord FakeStatus: the client keeps the real status, and only the
// status in the presence updates it sends to Discord is swapped. A plugin can
// neither hook IDENTIFY nor send a frame of its own, so the shown status
// applies from the next presence update the client sends (a status change, or
// going idle and back), and a reconnect shows the real status until then.

#[derive(Clone, Copy, PartialEq, Eq, sunbird_sdk::Choice)]
enum Real {
   #[choice(value = "dnd", label = "Do Not Disturb")]
   Dnd,
   #[choice(value = "online", label = "Online")]
   Online,
   #[choice(value = "idle", label = "Idle")]
   Idle,
   #[choice(value = "invisible", label = "Invisible")]
   Invisible,
   #[choice(value = "any", label = "Any status")]
   Any,
}

#[derive(Clone, Copy, sunbird_sdk::Choice)]
enum Shown {
   #[choice(value = "online", label = "Online")]
   Online,
   #[choice(value = "idle", label = "Idle")]
   Idle,
   #[choice(value = "dnd", label = "Do Not Disturb")]
   Dnd,
   #[choice(value = "invisible", label = "Invisible")]
   Invisible,
}

#[derive(sunbird_sdk::Settings)]
struct Options {
   #[setting(
      key = "whenRealStatus",
      title = "Real status",
      description = "Fake it only while your real status is this. Applies the next time your \
                     status changes",
      default = Real::Dnd
   )]
   when_real: Real,
   #[setting(
      key = "shownStatus",
      title = "Shown status",
      description = "Status everyone else sees. Applies the next time your status changes",
      default = Shown::Idle
   )]
   shown:     Shown,
}

thread_local! {
   static HOOK: RefCell<Option<SendHook>> = const { RefCell::new(None) };
}

struct FakeStatus;

#[sunbird_sdk::plugin(
   platform: "desktop",
   settings: Options,
   grants: [gateway_send],
   description: "Shows others a different status from your real one, like Idle while you are on \
                 Do Not Disturb (Desktop)",
   version: "1.0.0",
   author: "binn",
   // The first loader with the gateway_send grant.
   min_sunbird: "2026.12.11.0058",
)]
impl Plugin for FakeStatus {
   async fn init() -> Result<(), String> {
      let hook = intercept(0, SendOp::PresenceUpdate.op()).map_err(|err| err.name())?;
      HOOK.set(Some(hook));
      Ok(())
   }

   fn gateway_send(_tag: u32, _op: u32, d: String) -> Verdict {
      let Some(presence) = Value::parse(&d) else {
         return Verdict::Keep;
      };
      let Some(real) = presence.get("status").and_then(|status| status.text()) else {
         return Verdict::Keep;
      };
      let options = Options::load();
      let shown = options.shown.as_str();
      if (options.when_real != Real::Any && options.when_real.as_str() != real) || shown == real {
         return Verdict::Keep;
      }
      if presence.set("status", &format!(r#""{shown}""#)) {
         Verdict::Replace(presence.to_text())
      } else {
         Verdict::Keep
      }
   }
}
