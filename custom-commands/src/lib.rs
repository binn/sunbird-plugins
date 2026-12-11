use std::cell::RefCell;

use sunbird::plugin::{
   commands::{
      Argument,
      Branch,
      Command,
      CommandOption,
      CommandShape,
      Invocation,
      OptionKind,
      OptionValue,
      Outcome,
      Parameter,
      ParameterKind,
      Subcommand,
      Value,
      declare,
      declare_command,
   },
   log::{
      Level,
      write,
   },
   storage,
   types::Place,
};

// Like Vencord's CustomCommands. `/tags create` takes the name and message as
// options, since there is no modal to fill in, and a tag's `{{name}}` and
// `{{name=default}}` placeholders become its command's parameters.

const TAGS_KEY: &str = "tags";
/// The tag of `/tags`. A tag's own command is tagged with its place in the list, plus one.
const MANAGE: u32 = 0;
const EPHEMERAL: &str = "ephemeral";

#[derive(Clone, sunbird_sdk::FromJson, sunbird_sdk::ToJson)]
struct Saved {
   name:    String,
   message: String,
}

#[derive(Default)]
struct State {
   manage:   Option<Command>,
   tags:     Vec<Saved>,
   commands: Vec<Command>,
}

thread_local! {
   static STATE: RefCell<State> = RefCell::default();
}

/// A `{{name}}` or `{{name=default}}` placeholder of a tag's message.
struct Placeholder {
   name:    String,
   default: Option<String>,
}

impl Placeholder {
   fn parse(inner: &str) -> Option<Self> {
      let (name, default) = match inner.split_once('=') {
         Some((name, default)) => (name, Some(default.trim().to_owned())),
         None => (inner, None),
      };
      let name = name.trim().to_lowercase();
      (!name.is_empty()).then_some(Self { name, default })
   }
}

/// `message` with each `{{..}}` span replaced by what `fill` makes of it, or kept when it makes
/// nothing.
fn fill(message: &str, mut fill: impl FnMut(&Placeholder) -> Option<String>) -> String {
   let mut out = String::with_capacity(message.len());
   let mut rest = message;
   while let Some(open) = rest.find("{{") {
      let after = &rest[open + 2..];
      let Some(close) = after.find("}}") else {
         break;
      };
      out.push_str(&rest[..open]);
      match Placeholder::parse(&after[..close]).and_then(|placeholder| fill(&placeholder)) {
         Some(text) => out.push_str(&text),
         None => out.push_str(&rest[open..open + close + 4]),
      }
      rest = &after[close + 2..];
   }
   out.push_str(rest);
   out
}

/// The parameters a tag's command takes: one per placeholder, required ones first as Discord
/// wants them, then `ephemeral`.
fn parameters(message: &str) -> Vec<Parameter> {
   let mut found: Vec<Placeholder> = Vec::new();
   fill(message, |placeholder| {
      if placeholder.name != EPHEMERAL && found.iter().all(|other| other.name != placeholder.name) {
         found.push(Placeholder {
            name:    placeholder.name.clone(),
            default: placeholder.default.clone(),
         });
      }
      None
   });
   found.sort_by_key(|placeholder| placeholder.default.is_some());
   let mut parameters: Vec<Parameter> = found
      .into_iter()
      .map(|placeholder| {
         Parameter {
            description: placeholder.name.clone(),
            name:        placeholder.name,
            kind:        ParameterKind::Text,
            required:    placeholder.default.is_none(),
         }
      })
      .collect();
   parameters.push(Parameter {
      name:        EPHEMERAL.to_owned(),
      description: "Whether the response should only be visible to you".to_owned(),
      kind:        ParameterKind::Boolean,
      required:    false,
   });
   parameters
}

/// What running a tag's command with `arguments` says.
fn response(message: &str, arguments: &[Argument]) -> String {
   fill(message, |placeholder| {
      let given = arguments.iter().find_map(|argument| {
         match &argument.value {
            Value::Text(text) if argument.name == placeholder.name => Some(text.clone()),
            _ => None,
         }
      });
      given.or_else(|| placeholder.default.clone())
   })
   .replace("\\n", "\n")
}

/// Discord's rule for a command's name.
fn valid_name(name: &str) -> bool {
   (1..=32).contains(&name.chars().count())
      && name
         .chars()
         .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn save(tags: &[Saved]) {
   if let Err(err) = storage::set(TAGS_KEY, &tags.to_vec().to_json()) {
      write(Level::Warn, &format!("the tags were not saved: {err:?}"));
   }
}

/// Declares every tag's command anew, after dropping the ones declared before.
fn declare_tags(state: &mut State) {
   state.commands.clear();
   let mut tagged = MANAGE;
   for tag in &state.tags {
      tagged += 1;
      match declare(tagged, &tag.name, &tag.name, None, &parameters(&tag.message)) {
         Ok(command) => state.commands.push(command),
         Err(err) => write(Level::Warn, &format!("/{} was not declared: {err:?}", tag.name)),
      }
   }
}

fn manage_shape() -> CommandShape {
   let text = |name: &str, description: &str| {
      CommandOption {
         name: name.to_owned(),
         description: description.to_owned(),
         kind: OptionKind::Text,
         required: true,
         ..Default::default()
      }
   };
   let leaf = |name: &str, description: &str, options| {
      Branch::Subcommand(Subcommand {
         name: name.to_owned(),
         description: description.to_owned(),
         options,
      })
   };
   CommandShape::Subcommands(vec![
      leaf("create", "Create a new tag", vec![
         text("tag-name", "The name of the tag, which becomes its command"),
         text(
            "message",
            "What it sends: {{name}} and {{name=default}} become parameters, \\n a new line",
         ),
      ]),
      leaf("list", "List all your tags", Vec::new()),
      leaf("delete", "Remove a tag by name", vec![text(
         "tag-name",
         "The name of the tag",
      )]),
   ])
}

fn option(invocation: &Invocation, name: &str) -> Option<String> {
   invocation.arguments.iter().find_map(|argument| {
      match &argument.value {
         OptionValue::Text(text) if argument.name == name => Some(text.trim().to_owned()),
         _ => None,
      }
   })
}

fn create(state: &mut State, name: String, message: String) -> String {
   if !valid_name(&name) {
      return "A tag's name is 1 to 32 lowercase letters, digits, `-` or `_`.".to_owned();
   }
   if name == "tags" || state.tags.iter().any(|tag| tag.name == name) {
      return format!("A tag with the name **{name}** already exists!");
   }
   if message.is_empty() {
      return "A tag needs a message.".to_owned();
   }
   state.tags.push(Saved {
      name: name.clone(),
      message,
   });
   save(&state.tags);
   declare_tags(state);
   format!("Successfully created the tag **{name}**! Use it with `/{name}`.")
}

fn list(state: &State) -> String {
   if state.tags.is_empty() {
      return "Woops! There are no tags yet, use `/tags create` to create one!".to_owned();
   }
   state
      .tags
      .iter()
      .map(|tag| {
         let short: String = tag.message.chars().take(72).collect();
         let more = if tag.message.chars().count() > 72 { "..." } else { "" };
         format!("`{}`: {}{more}", tag.name, short.replace("\\n", " "))
      })
      .collect::<Vec<_>>()
      .join("\n")
}

fn delete(state: &mut State, name: &str) -> String {
   let before = state.tags.len();
   state.tags.retain(|tag| tag.name != name);
   if state.tags.len() == before {
      return format!("A tag with the name **{name}** does not exist!");
   }
   save(&state.tags);
   declare_tags(state);
   format!("Successfully deleted the tag **{name}**!")
}

struct CustomCommands;

#[sunbird_sdk::plugin(
   grants: [],
   description: "Allows you to create custom slash commands / tags",
   version: "1.0.0",
   author: "Ven, Luna, binn",
)]
impl Plugin for CustomCommands {
   async fn init() -> Result<(), String> {
      let manage = declare_command(
         MANAGE,
         "tags",
         "Manage all custom commands",
         None,
         &manage_shape(),
      )
      .map_err(|err| format!("/tags was not declared: {err:?}"))?;
      let tags = storage::get(TAGS_KEY)
         .and_then(|json| Vec::<Saved>::parse(&json))
         .unwrap_or_default();
      STATE.with_borrow_mut(|state| {
         state.manage = Some(manage);
         state.tags = tags;
         declare_tags(state);
      });
      Ok(())
   }

   async fn invoked(_tag: u32, invocation: Invocation, _place: Place) -> Outcome {
      let reply = STATE.with_borrow_mut(|state| {
         match invocation.path.first().map(String::as_str) {
            Some("create") => {
               create(
                  state,
                  option(&invocation, "tag-name").unwrap_or_default(),
                  option(&invocation, "message").unwrap_or_default(),
               )
            },
            Some("list") => list(state),
            Some("delete") => delete(state, &option(&invocation, "tag-name").unwrap_or_default()),
            _ => "Use `/tags create`, `/tags list` or `/tags delete`.".to_owned(),
         }
      });
      Outcome::Reply(reply)
   }

   async fn command_with(tag: u32, arguments: Vec<Argument>, _place: Place) -> Outcome {
      let message = STATE.with_borrow(|state| {
         let index = usize::try_from(tag.checked_sub(MANAGE + 1)?).ok()?;
         Some(state.tags.get(index)?.message.clone())
      });
      let Some(message) = message else {
         return Outcome::None;
      };
      let ephemeral = arguments.iter().any(|argument| {
         argument.name == EPHEMERAL && matches!(argument.value, Value::Boolean(true))
      });
      let text = response(&message, &arguments);
      if ephemeral { Outcome::Reply(text) } else { Outcome::Send(text) }
   }
}
