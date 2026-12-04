use std::sync::Mutex;

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::home_assistant::model::fixtures::{large_home, state};
use crate::home_assistant::model::{Home as HomeModel, StateEntry};
use crate::home_assistant::{HaError, Query, ServiceCall};
use crate::inference::{DEFAULT_TIMEOUT, Endpoints};
use crate::models::{CloudProvider, catalog};

/// Applies the result of each service call to the cache, like Home Assistant's state events.
struct FakeHomeAssistant<'a> {
    cache: &'a HomeCache,
    calls: Mutex<Vec<ServiceCall>>,
    fail: bool,
    /// States Home Assistant reports on a fresh read, when they differ from the cache.
    actual: Mutex<Vec<StateEntry>>,
    /// Answers to read-only queries. A logbook answer fits any start time.
    answers: Mutex<Vec<(Query, Value)>>,
}

impl HomeApi for FakeHomeAssistant<'_> {
    async fn query(&self, query: &Query) -> Result<Value, HaError> {
        let same = |known: &Query| match (known, query) {
            (Query::Logbook { entity_ids: a, .. }, Query::Logbook { entity_ids: b, .. }) => a == b,
            _ => known == query,
        };
        self.answers
            .lock()
            .unwrap()
            .iter()
            .find(|(known, _)| same(known))
            .map(|(_, answer)| answer.clone())
            .ok_or(HaError::Request {
                code: "unauthorized".into(),
                message: "Unauthorized".into(),
            })
    }

    async fn call_service(&self, call: &ServiceCall) -> Result<(), HaError> {
        self.calls.lock().unwrap().push(call.clone());
        if self.fail {
            return Err(HaError::Timeout);
        }
        for id in &call.entity_ids {
            let mut attributes = self.cache.read().entity(id).unwrap().attributes.clone();
            let new_state = match call.service {
                "turn_off" => "off",
                "open_cover" => "open",
                "close_cover" => "closed",
                "lock" => "locked",
                "unlock" => "unlocked",
                _ => "on",
            };
            if let Some(percent) = call.data.get("brightness_pct").and_then(Value::as_f64) {
                attributes.insert(
                    "brightness".into(),
                    json!((percent * 255.0 / 100.0).round()),
                );
            }
            // Setting a temperature keeps the current mode, as in Home Assistant.
            let new_state = match call.data.get("temperature") {
                Some(temperature) => {
                    attributes.insert("temperature".into(), temperature.clone());
                    self.cache.read().entity(id).unwrap().state.clone()
                }
                None => new_state.to_owned(),
            };
            let entry = StateEntry {
                entity_id: id.clone(),
                state: new_state,
                attributes,
            };
            self.cache.update(|home| home.apply_state(id, Some(entry)));
        }
        Ok(())
    }

    async fn refresh_states(&self) -> Result<(), HaError> {
        for entry in self.actual.lock().unwrap().drain(..) {
            self.cache
                .update(|home| home.apply_state(&entry.entity_id.clone(), Some(entry)));
        }
        Ok(())
    }
}

/// Replies with each scripted message in turn and records what it was sent.
struct ScriptedModel {
    replies: Mutex<Vec<ChatMessage>>,
    received: Mutex<Vec<Vec<ChatMessage>>>,
}

impl ScriptedModel {
    fn new(replies: Vec<ChatMessage>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().rev().collect()),
            received: Mutex::default(),
        }
    }

    /// For requests that must never reach the model.
    fn unused() -> Self {
        Self::new(vec![])
    }

    fn passes(&self) -> usize {
        self.received.lock().unwrap().len()
    }

    fn last_message(&self) -> ChatMessage {
        let received = self.received.lock().unwrap();
        received.last().unwrap().last().unwrap().clone()
    }
}

impl Chat for ScriptedModel {
    async fn chat(
        &self,
        messages: &[ChatMessage],
        _: &Value,
    ) -> Result<Completion, InferenceError> {
        self.received.lock().unwrap().push(messages.to_vec());
        let message = self
            .replies
            .lock()
            .unwrap()
            .pop()
            .ok_or(InferenceError::Request("no scripted reply".into()))?;
        Ok(Completion {
            message,
            timings: Timings::default(),
        })
    }
}

fn tool_call(name: &str, arguments: Value) -> ChatMessage {
    ChatMessage {
        tool_calls: vec![ToolCall {
            id: "call-1".into(),
            function: FunctionCall {
                name: name.into(),
                arguments,
            },
        }],
        ..ChatMessage::new(Role::Assistant, "")
    }
}

fn text(content: &str) -> ChatMessage {
    ChatMessage::new(Role::Assistant, content)
}

/// Real-model tests can add entities with `LUNA_TEST_EXTRA_ENTITIES` to measure a larger home.
fn test_home() -> HomeModel {
    let extra = std::env::var("LUNA_TEST_EXTRA_ENTITIES").map_or(0, |extra| extra.parse().unwrap());
    let mut home = large_home(extra);
    home.apply_state(
        "light.front_porch",
        Some(state(
            "light.front_porch",
            "off",
            json!({"friendly_name": "Front Porch", "supported_color_modes": ["brightness"]}),
        )),
    );
    home.apply_state(
        "sensor.time",
        Some(state(
            "sensor.time",
            "17:19",
            json!({"friendly_name": "Time"}),
        )),
    );
    home
}

/// One conversation: a cache, a fake Home Assistant, and memory carried between requests.
struct Conversation {
    cache: HomeCache,
    memory: Mutex<Memory>,
}

impl Conversation {
    fn new() -> Self {
        Self {
            cache: HomeCache::new(test_home()),
            memory: Mutex::default(),
        }
    }

    fn api(&self) -> FakeHomeAssistant<'_> {
        FakeHomeAssistant {
            cache: &self.cache,
            calls: Mutex::default(),
            fail: false,
            actual: Mutex::default(),
            answers: Mutex::default(),
        }
    }

    async fn ask(&self, model: &ScriptedModel, request: &str) -> Reply {
        let api = self.api();
        self.ask_with(model, &api, request).await
    }

    async fn ask_with(
        &self,
        model: &impl Chat,
        api: &FakeHomeAssistant<'_>,
        request: &str,
    ) -> Reply {
        self.ask_after(model, api, &[], request).await.unwrap()
    }

    async fn ask_after(
        &self,
        model: &impl Chat,
        api: &FakeHomeAssistant<'_>,
        history: &[Interaction],
        request: &str,
    ) -> Result<Reply, AssistantError> {
        let home = Home {
            cache: &self.cache,
            api,
            connected: true,
        };
        let mut memory = self.memory();
        let reply = respond(
            model,
            home,
            history,
            &mut memory,
            request,
            &CancellationToken::new(),
        )
        .await;
        *self.memory.lock().unwrap() = memory;
        reply
    }

    fn memory(&self) -> Memory {
        self.memory.lock().unwrap().clone()
    }

    fn state(&self, id: &str) -> String {
        self.cache.read().entity(id).unwrap().state.clone()
    }

    fn set(&self, id: &str, value: &str, attributes: Value) {
        let mut entry = state(id, value, attributes);
        let current = self
            .cache
            .read()
            .entity(id)
            .map(|entity| entity.name.clone());
        if let Some(name) = current {
            entry.attributes.insert("friendly_name".into(), json!(name));
        }
        self.cache.update(|home| home.apply_state(id, Some(entry)));
    }
}

#[tokio::test]
async fn simple_commands_skip_the_model_and_report_verified_state() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    let reply = conversation.ask(&model, "Turn on the porch light.").await;
    assert_eq!(reply.text, "Done.");
    assert!(reply.results.is_empty());
    assert_eq!(reply.metrics.route, Route::Direct);
    assert_eq!(model.passes(), 0);
    assert_eq!(conversation.state("light.front_porch"), "on");
}

#[tokio::test]
async fn a_short_conversation_reads_naturally_and_varies() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    let mut replies = Vec::new();
    for request in [
        "Luna, turn on the porch light.",
        "Make it 50%.",
        "Actually, make it 20%.",
        "Thanks.",
    ] {
        replies.push(conversation.ask(&model, request).await.text);
    }
    assert_eq!(
        replies,
        ["Done.", "You got it, 50%.", "Okay, 20%.", "Happy to help."]
    );
    assert_eq!(model.passes(), 0);
}

#[tokio::test]
async fn state_queries_and_time_come_from_home_assistant() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    assert_eq!(
        conversation.ask(&model, "Is the garage open?").await.text,
        "Nope, it's closed."
    );
    assert_eq!(
        conversation.ask(&model, "What time is it?").await.text,
        "It's 5:19 PM."
    );
    assert_eq!(model.passes(), 0);
}

#[tokio::test]
async fn follow_up_pronouns_refer_to_the_previous_device() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    conversation.ask(&model, "Turn on the porch light.").await;
    let reply = conversation.ask(&model, "Turn it off").await;
    assert_eq!(reply.text, "You got it.");
    assert_eq!(conversation.state("light.front_porch"), "off");
}

#[tokio::test]
async fn revert_restores_the_recorded_previous_state() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    conversation.ask(&model, "Turn on the porch light.").await;
    let reply = conversation.ask(&model, "oh wait. revert that").await;
    assert_eq!(reply.text, "Reverted.");
    assert_eq!(conversation.state("light.front_porch"), "off");
    assert_eq!(model.passes(), 0);
}

#[tokio::test]
async fn revert_restores_brightness_rather_than_toggling() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    conversation.ask(&model, "Turn off the hallway light").await;
    conversation.ask(&model, "undo").await;
    let hallway = conversation
        .cache
        .read()
        .entity("light.hallway")
        .unwrap()
        .clone();
    assert_eq!(hallway.state, "on");
    assert_eq!(hallway.attributes["brightness"], json!(128.0));
}

#[tokio::test]
async fn repeated_commands_keep_the_original_state_for_revert() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    assert_eq!(
        conversation
            .ask(&model, "Turn on the porch light")
            .await
            .text,
        "Done."
    );
    assert_eq!(
        conversation
            .ask(&model, "Turn on the porch light")
            .await
            .text,
        "You got it."
    );
    conversation.ask(&model, "Revert that").await;
    assert_eq!(conversation.state("light.front_porch"), "off");
}

#[tokio::test]
async fn revert_without_history_changes_nothing() {
    let conversation = Conversation::new();
    let reply = conversation
        .ask(&ScriptedModel::unused(), "Revert that.")
        .await;
    assert_eq!(reply.text, "There's nothing to undo.");
}

#[tokio::test]
async fn are_you_sure_reads_home_assistant_again() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    conversation.ask(&model, "Is the garage open?").await;
    assert_eq!(
        conversation.ask(&model, "Are you sure?").await.text,
        "Yes, I checked. It's closed."
    );

    let api = conversation.api();
    api.actual.lock().unwrap().push(state(
        "cover.garage_door",
        "open",
        json!({"device_class": "garage", "supported_features": 3, "friendly_name": "garage door"}),
    ));
    let reply = conversation.ask_with(&model, &api, "Are you sure?").await;
    assert_eq!(reply.text, "I checked again. Garage door is open.");
}

#[tokio::test]
async fn remembered_states_are_never_treated_as_current() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    assert_eq!(
        conversation
            .ask(&model, "Is the porch light on?")
            .await
            .text,
        "Nope, it's off."
    );
    conversation.set("light.front_porch", "on", json!({}));
    assert_eq!(
        conversation.ask(&model, "Is it on?").await.text,
        "Yep, it's on."
    );
}

#[tokio::test]
async fn security_sensitive_commands_wait_for_confirmation() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    let api = conversation.api();
    let reply = conversation
        .ask_with(&model, &api, "Unlock the front door")
        .await;
    assert_eq!(reply.text, "Unlock front door?");
    assert_eq!(reply.confirmation.len(), 1);
    assert!(api.calls.lock().unwrap().is_empty());

    let home = Home {
        cache: &conversation.cache,
        api: &api,
        connected: true,
    };
    let confirmed = confirm(home, &mut conversation.memory(), &reply.confirmation).await;
    assert_eq!(confirmed.text, "Front door is unlocked.");
}

#[tokio::test]
async fn reverting_an_unlock_never_skips_confirmation() {
    let conversation = Conversation::new();
    conversation.set("lock.front_door", "unlocked", json!({}));
    let model = ScriptedModel::unused();
    conversation.ask(&model, "Lock the front door").await;
    let reply = conversation.ask(&model, "Revert that").await;
    assert_eq!(reply.text, "Unlock front door?");
    assert_eq!(conversation.state("lock.front_door"), "locked");
}

#[tokio::test]
async fn brightness_and_temperature_follow_ups_skip_the_model() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    conversation.ask(&model, "Turn on the porch light").await;
    assert_eq!(
        conversation.ask(&model, "brightness 50%").await.text,
        "You got it, 50%."
    );
    assert_eq!(
        conversation
            .ask(&model, "Can you set the brightness to 10%")
            .await
            .text,
        "Okay, 10%."
    );
    conversation.ask(&model, "Is the thermostat on?").await;
    assert_eq!(
        conversation.ask(&model, "set it to 22").await.text,
        "Set to 22°."
    );
    assert_eq!(model.passes(), 0);
}

#[tokio::test]
async fn failed_commands_are_reported_and_not_remembered_as_changes() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    let mut api = conversation.api();
    api.fail = true;
    let reply = conversation
        .ask_with(&model, &api, "Turn on the porch light")
        .await;
    assert_eq!(
        reply.text,
        "Front Porch didn't respond. Try again in a moment."
    );
    assert!(conversation.memory().last_action.is_empty());
}

#[tokio::test]
async fn several_matches_ask_which_one_and_a_single_match_acts() {
    let conversation = Conversation::new();
    conversation.set(
        "light.back_porch",
        "off",
        json!({"friendly_name": "Back Porch"}),
    );
    let model = ScriptedModel::unused();
    let reply = conversation.ask(&model, "Turn on the porch light").await;
    assert_eq!(reply.text, "Which one: Back Porch or Front Porch?");
    assert_eq!(conversation.state("light.front_porch"), "off");
    let reply = conversation.ask(&model, "Is the AC on?").await;
    assert_eq!(reply.text, "Yes, it's set to heat.");
    assert_eq!(conversation.memory().referenced[0].id, "climate.thermostat");
}

#[tokio::test]
async fn model_actions_take_one_pass_and_respect_exclusions() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![tool_call(
        "control",
        json!({"action": "turn_off", "target": {"floors": ["downstairs"], "domains": ["light"], "exclude_entities": ["light.hallway"]}}),
    )]);
    let reply = conversation
        .ask(&model, "Turn off the lights downstairs except the hallway")
        .await;
    assert_eq!(reply.text, "Kitchen and living room lamp are off.");
    assert_eq!(reply.metrics.passes, 1);
    assert_eq!(conversation.state("light.hallway"), "on");
    assert_eq!(conversation.state("light.kitchen"), "off");
}

#[tokio::test]
async fn reversing_calls_are_rejected_before_anything_runs() {
    let conversation = Conversation::new();
    let mut both = tool_call(
        "control",
        json!({"action": "turn_off", "target": {"floors": ["downstairs"], "domains": ["light"]}}),
    );
    both.tool_calls.push(ToolCall {
        id: "call-2".into(),
        function: FunctionCall {
            name: "control".into(),
            arguments: json!({"action": "turn_on", "target": {"entities": ["light.hallway"]}}),
        },
    });
    let model = ScriptedModel::new(vec![
        both,
        tool_call(
            "control",
            json!({"action": "turn_off", "target": {"floors": ["downstairs"], "domains": ["light"], "exclude_entities": ["light.hallway"]}}),
        ),
    ]);
    let api = conversation.api();
    let reply = conversation
        .ask_with(
            &model,
            &api,
            "Turn off the lights downstairs except the hallway",
        )
        .await;
    let touched: Vec<String> = api
        .calls
        .lock()
        .unwrap()
        .iter()
        .flat_map(|call| call.entity_ids.clone())
        .collect();
    assert!(!touched.contains(&"light.hallway".to_string()));
    assert_eq!(reply.text, "Kitchen and living room lamp are off.");
    assert_eq!(reply.metrics.passes, 2);
}

#[tokio::test]
async fn turning_on_and_setting_a_value_together_is_not_a_conflict() {
    let conversation = Conversation::new();
    conversation.set(
        "light.bedroom",
        "off",
        json!({"supported_color_modes": ["brightness"]}),
    );
    let mut both = tool_call(
        "control",
        json!({"action": "turn_on", "target": {"entities": ["light.bedroom"]}}),
    );
    both.tool_calls.push(ToolCall {
        id: "call-2".into(),
        function: FunctionCall {
            name: "control".into(),
            arguments: json!({"action": "set_brightness", "target": {"entities": ["light.bedroom"]}, "value": 40}),
        },
    });
    let model = ScriptedModel::new(vec![both]);
    let reply = conversation
        .ask(&model, "Turn on the bedroom light at 40%")
        .await;
    assert_eq!(reply.text, "Bedroom is on. Bedroom is at 40%.");
    assert_eq!(reply.metrics.passes, 1);
}

#[tokio::test]
async fn a_device_that_cannot_do_the_action_is_reported_with_any_substitute() {
    let conversation = Conversation::new();
    let mut both = tool_call(
        "control",
        json!({"action": "turn_on", "target": {"entities": ["climate.thermostat"]}}),
    );
    both.tool_calls.push(ToolCall {
        id: "call-2".into(),
        function: FunctionCall {
            name: "control".into(),
            arguments: json!({"action": "set_temperature", "target": {"entities": ["climate.thermostat"]}, "value": 26}),
        },
    });
    let model = ScriptedModel::new(vec![both, text("")]);
    let reply = conversation
        .ask(&model, "Turn the thermostat on and set it to 26")
        .await;
    assert_eq!(
        reply.text,
        "Thermostat can't turn on. Thermostat is set to 26°."
    );
}

#[tokio::test]
async fn the_out_of_scope_reply_is_never_used_after_a_tool_call() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![
        tool_call(
            "control",
            json!({"action": "set_brightness", "target": {"entities": ["light.made_up"]}, "value": 50}),
        ),
        text(OUT_OF_SCOPE),
    ]);
    let reply = conversation.ask(&model, "dim the thing over there").await;
    assert_eq!(
        reply.text,
        "I couldn't do that. Try naming the device and what to change."
    );
}

#[tokio::test]
async fn reading_states_takes_a_second_pass() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![
        tool_call("get_states", json!({"target": {"areas": ["bedroom"]}})),
        text("It's 18.2°C in the bedroom."),
    ]);
    let reply = conversation
        .ask(&model, "Is it colder upstairs than in the hallway?")
        .await;
    assert_eq!(reply.text, "It's 18.2°C in the bedroom.");
    assert_eq!(reply.metrics.passes, 2);
    assert!(model.last_message().content.contains("18.2°C"));
}

#[tokio::test]
async fn model_requests_include_the_conversation_context() {
    let conversation = Conversation::new();
    conversation
        .ask(&ScriptedModel::unused(), "Turn on the porch light")
        .await;
    let model = ScriptedModel::new(vec![tool_call(
        "control",
        json!({"action": "set_brightness", "target": {"entities": ["light.front_porch"]}, "value": 80}),
    )]);
    let reply = conversation.ask(&model, "Set it to something cozy").await;
    assert_eq!(reply.text, "Front Porch is at 80%.");
    let sent = model.received.lock().unwrap()[0].clone();
    let user = &sent.last().unwrap().content;
    assert!(user.contains("Recently referenced"));
    assert!(user.contains("Front Porch [light.front_porch]: on"));
    assert!(
        user.contains("States before the last action:\n- Front Porch [light.front_porch]: off")
    );
    assert!(user.ends_with("Request: Set it to something cozy"));
}

#[tokio::test]
async fn the_shared_prompt_prefix_does_not_change_between_requests() {
    let conversation = Conversation::new();
    let first = ScriptedModel::new(vec![text(OUT_OF_SCOPE)]);
    let second = ScriptedModel::new(vec![text("Which room?")]);
    conversation.ask(&first, "Who wrote Hamlet?").await;
    conversation.ask(&second, "It's too bright").await;
    let system = |model: &ScriptedModel| model.received.lock().unwrap()[0][0].clone();
    assert_eq!(system(&first), system(&second));
    assert!(system(&first).content.contains(OUT_OF_SCOPE));
    assert!(!system(&first).content.contains("Possibly relevant"));
}

#[tokio::test]
async fn out_of_scope_requests_get_the_model_reply_without_actions() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![text("I can only help with your home.")]);
    let api = conversation.api();
    let reply = conversation
        .ask_with(&model, &api, "Who wrote Hamlet?")
        .await;
    assert_eq!(reply.text, "I can only help with your home.");
    assert!(api.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn invalid_tool_calls_are_returned_to_the_model() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![
        tool_call(
            "control",
            json!({"action": "turn_off", "target": {"entities": ["light.made_up"]}}),
        ),
        text("I couldn't find that light. Which one did you mean?"),
    ]);
    let api = conversation.api();
    let reply = conversation
        .ask_with(&model, &api, "Turn off the made up thing")
        .await;
    assert!(api.calls.lock().unwrap().is_empty());
    assert_eq!(
        reply.text,
        "I couldn't find that light. Which one did you mean?"
    );
    assert!(
        model
            .last_message()
            .content
            .contains("unknown entity id: light.made_up")
    );
}

#[tokio::test]
async fn sensitive_model_actions_wait_for_confirmation() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![tool_call(
        "control",
        json!({"action": "open", "target": {"entities": ["cover.garage_door"]}}),
    )]);
    let api = conversation.api();
    let reply = conversation
        .ask_with(&model, &api, "I'm leaving, let the car out")
        .await;
    assert_eq!(reply.text, "Open garage door?");
    assert_eq!(reply.confirmation.len(), 1);
    assert!(api.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn disconnected_home_assistant_is_reported() {
    let cache = HomeCache::new(test_home());
    let api = FakeHomeAssistant {
        cache: &cache,
        calls: Mutex::default(),
        fail: false,
        actual: Mutex::default(),
        answers: Mutex::default(),
    };
    let home = Home {
        cache: &cache,
        api: &api,
        connected: false,
    };
    let reply = respond(
        &ScriptedModel::unused(),
        home,
        &[],
        &mut Memory::default(),
        "What time is it?",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(reply.text, direct::NOT_CONNECTED);
}

#[tokio::test]
async fn inference_errors_are_returned() {
    let cache = HomeCache::new(test_home());
    let api = FakeHomeAssistant {
        cache: &cache,
        calls: Mutex::default(),
        fail: false,
        actual: Mutex::default(),
        answers: Mutex::default(),
    };
    let home = Home {
        cache: &cache,
        api: &api,
        connected: true,
    };
    let result = respond(
        &ScriptedModel::unused(),
        home,
        &[],
        &mut Memory::default(),
        "hi",
        &CancellationToken::new(),
    )
    .await;
    assert!(matches!(result, Err(AssistantError::Inference(_))));
}

#[tokio::test]
async fn cancelled_requests_stop_before_the_model_answers() {
    let cache = HomeCache::new(test_home());
    let api = FakeHomeAssistant {
        cache: &cache,
        calls: Mutex::default(),
        fail: false,
        actual: Mutex::default(),
        answers: Mutex::default(),
    };
    let home = Home {
        cache: &cache,
        api: &api,
        connected: true,
    };
    let cancel = CancellationToken::new();
    cancel.cancel();
    let model = ScriptedModel::new(vec![text("hello")]);
    let result = respond(&model, home, &[], &mut Memory::default(), "hi", &cancel).await;
    assert_eq!(result, Err(AssistantError::Cancelled));
}

#[test]
fn history_never_includes_result_lines() {
    let interaction = Interaction {
        id: 1,
        created_at: now_millis(),
        request: "turn on porch light".into(),
        response: "Front Porch is on.".into(),
        results: vec!["Turned on Front Porch.".into()],
        awaiting_confirmation: false,
    };
    let messages = history_messages(&[interaction]);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].content, "Front Porch is on.");
}

#[test]
fn model_replies_drop_narration_and_keep_two_sentences() {
    assert_eq!(
        answer(
            "The request is cut off and doesn't clearly ask about the home. I'll ask for \
             clarification. Could you finish your question? I'm not sure what you're asking about."
        )
        .unwrap(),
        "Could you finish your question? I'm not sure what you're asking about."
    );
    assert_eq!(
        answer("Yep, the 2.4G is on. The 5G is off. The 6G is unavailable.").unwrap(),
        "Yep, the 2.4G is on. The 5G is off."
    );
    assert_eq!(answer("It's 26.5° inside").unwrap(), "It's 26.5° inside");
}

#[test]
fn answers_remove_reasoning_and_em_dashes() {
    assert_eq!(
        answer("<think>hmm</think> It's 20° \u{2014} warm.").unwrap(),
        "It's 20°, warm."
    );
    assert_eq!(answer("I'll turn off the lights."), None);
    assert_eq!(answer(""), None);
}

#[tokio::test]
async fn announcements_beside_verified_results_are_replaced_by_the_results() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![
        tool_call(
            "get_states",
            json!({"target": {"entities": ["light.hallway"]}}),
        ),
        tool_call(
            "control",
            json!({"action": "activate", "target": {"entities": ["scene.movie_night"]}}),
        ),
        text("I'll turn off the lights and start movie night."),
    ]);
    let reply = conversation.ask(&model, "I'm heading to bed").await;
    assert!(!reply.text.contains("I'll"), "{}", reply.text);
}

#[tokio::test]
async fn brightening_a_light_at_full_brightness_changes_nothing() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    let reply = conversation
        .ask(&model, "Make the living room lamp brighter")
        .await;
    assert_eq!(reply.text, "It's already as bright as it goes.");
}

#[tokio::test]
async fn the_home_s_time_is_always_in_the_request_context() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![text("It's 5:19 PM.")]);
    conversation.ask(&model, "Wutem is it right now").await;
    assert_eq!(model.passes(), 1);
    assert!(
        model
            .last_message()
            .content
            .contains("Time from Home Assistant:"),
        "{}",
        model.last_message().content
    );
}

#[tokio::test]
async fn weather_comes_from_the_home_s_weather_entity() {
    let conversation = Conversation::new();
    conversation.cache.update(|home| {
        home.apply_state(
            "weather.forecast_home",
            Some(state(
                "weather.forecast_home",
                "partlycloudy",
                json!({"friendly_name": "Forecast Home", "temperature": 18.5}),
            )),
        )
    });
    let model = ScriptedModel::new(vec![text("It's partly cloudy and 18.5°.")]);

    conversation.ask(&model, "What's the weather like?").await;

    let context = model.last_message().content;
    assert!(
        context.contains("[weather.forecast_home]: partlycloudy, temperature 18.5°"),
        "{context}"
    );
    let readable = &tools::definitions()[0]["function"]["parameters"]["properties"]["target"]["properties"]
        ["domains"]["items"]["enum"];
    assert!(readable.as_array().unwrap().contains(&json!("weather")));
}

#[test]
fn instructions_keep_every_answer_grounded_in_the_home() {
    for rule in [
        "Answer only from this home's data",
        "Call get_states only for devices that are not listed",
        "Never offer to look something up",
        "Never mention the request context",
    ] {
        assert!(INSTRUCTIONS.contains(rule), "{rule}");
    }
}

fn cloud_client(server: &MockServer) -> CloudClient {
    let endpoints = Endpoints {
        openai: format!("{}/openai", server.uri()),
        openai_transcription: format!("{}/transcriptions", server.uri()),
        anthropic: format!("{}/anthropic", server.uri()),
    };
    CloudClient::new(endpoints, DEFAULT_TIMEOUT).unwrap()
}

fn cloud(client: &CloudClient, provider: CloudProvider) -> Provider<'_> {
    let id = catalog::default_cloud_model(provider);
    Provider::Cloud {
        client,
        model: catalog::cloud_model(provider, &id).unwrap(),
        key: AccessToken::new("test-key".into()).unwrap(),
    }
}

fn anthropic_tool_use(arguments: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "content": [{"type": "tool_use", "id": "toolu_1", "name": "control", "input": arguments}],
        "usage": {"input_tokens": 1200, "output_tokens": 30}
    }))
}

fn openai_reply(message: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "choices": [{"message": message}],
        "usage": {"prompt_tokens": 1200, "completion_tokens": 30}
    }))
}

async fn sent_bodies(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.body_json().unwrap())
        .collect()
}

#[tokio::test]
async fn cloud_tool_calls_are_validated_and_executed_locally() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/anthropic"))
        .respond_with(anthropic_tool_use(json!({"action": "turn_off",
            "target": {"floors": ["downstairs"], "domains": ["light"], "exclude_entities": ["light.hallway"]}})))
        .mount(&server)
        .await;
    let client = cloud_client(&server);
    let conversation = Conversation::new();

    let reply = conversation
        .ask_with(
            &cloud(&client, CloudProvider::Anthropic),
            &conversation.api(),
            "Turn off the lights downstairs except the hallway",
        )
        .await;

    assert_eq!(reply.text, "Kitchen and living room lamp are off.");
    assert_eq!(reply.metrics.passes, 1);
    assert_eq!(conversation.state("light.kitchen"), "off");
    assert_eq!(conversation.state("light.hallway"), "on");
    let body = &sent_bodies(&server).await[0];
    let tools: Vec<_> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].clone())
        .collect();
    assert_eq!(tools, ["get_states", "control", "get_details"]);
    assert!(!body.to_string().contains("test-key"));
}

#[tokio::test]
async fn cloud_calls_for_unknown_devices_change_nothing() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(openai_reply(json!({"role": "assistant", "content": null,
            "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "control",
                "arguments": "{\"action\":\"turn_on\",\"target\":{\"entities\":[\"light.made_up\"]}}"}}]})))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(openai_reply(
            json!({"role": "assistant", "content": "Which light did you mean?"}),
        ))
        .mount(&server)
        .await;
    let client = cloud_client(&server);
    let conversation = Conversation::new();
    let api = conversation.api();

    let reply = conversation
        .ask_with(
            &cloud(&client, CloudProvider::OpenAi),
            &api,
            "Turn on the reading nook light",
        )
        .await;

    assert_eq!(reply.text, "Which light did you mean?");
    assert!(api.calls.lock().unwrap().is_empty());
    let second = &sent_bodies(&server).await[1];
    let result = second["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["role"], "tool");
    assert!(result["content"].as_str().unwrap().starts_with("Rejected"));
}

#[tokio::test]
async fn a_provider_failure_after_an_action_reports_it_without_repeating_it() {
    let conversation = Conversation::new();
    let mut calls = tool_call(
        "control",
        json!({"action": "turn_on", "target": {"entities": ["light.front_porch"]}}),
    );
    calls.tool_calls.push(ToolCall {
        id: "call-2".into(),
        function: FunctionCall {
            name: "get_states".into(),
            arguments: json!({"target": {"entities": ["sensor.time"]}}),
        },
    });
    let model = ScriptedModel::new(vec![calls]);
    let api = conversation.api();

    let reply = conversation
        .ask_after(
            &model,
            &api,
            &[],
            "Turn on the porch light and check the clock",
        )
        .await
        .unwrap();

    assert_eq!(model.passes(), 2);
    assert!(reply.text.contains("Front Porch"), "{}", reply.text);
    assert_eq!(api.calls.lock().unwrap().len(), 1);
    assert_eq!(conversation.state("light.front_porch"), "on");
    assert_eq!(conversation.memory().last_action[0].id, "light.front_porch");
}

#[tokio::test]
async fn switching_providers_keeps_the_conversation() {
    let conversation = Conversation::new();
    let local = ScriptedModel::new(vec![tool_call(
        "control",
        json!({"action": "turn_off", "target": {"floors": ["downstairs"], "domains": ["light"], "exclude_entities": ["light.hallway"]}}),
    )]);
    let request = "Turn off the lights downstairs except the hallway";
    let first = conversation.ask(&local, request).await;
    let history = [Interaction {
        id: 1,
        created_at: now_millis(),
        request: request.into(),
        response: first.text.clone(),
        results: Vec::new(),
        awaiting_confirmation: false,
    }];
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "content": [{"type": "text", "text": "They were turned off a moment ago."}],
            "usage": {"input_tokens": 1200, "output_tokens": 10}
        })))
        .mount(&server)
        .await;
    let client = cloud_client(&server);

    let reply = conversation
        .ask_after(
            &cloud(&client, CloudProvider::Anthropic),
            &conversation.api(),
            &history,
            "Why did you do that to them?",
        )
        .await
        .unwrap();

    assert_eq!(reply.text, "They were turned off a moment ago.");
    let body = sent_bodies(&server).await.remove(0);
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages[0]["content"][0]["text"], request);
    assert_eq!(
        messages[1]["content"][0]["text"],
        "Kitchen and living room lamp are off."
    );
    let context = messages[2]["content"][0]["text"].as_str().unwrap();
    assert!(context.contains("light.kitchen"), "{context}");
}

#[tokio::test]
async fn cancelling_stops_a_cloud_request_in_flight() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            openai_reply(json!({"role": "assistant", "content": "Late."}))
                .set_delay(Duration::from_secs(10)),
        )
        .mount(&server)
        .await;
    let client = cloud_client(&server);
    let conversation = Conversation::new();
    let api = conversation.api();
    let home = Home {
        cache: &conversation.cache,
        api: &api,
        connected: true,
    };
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.cancel();
    });
    let started = Instant::now();

    let result = respond(
        &cloud(&client, CloudProvider::OpenAi),
        home,
        &[],
        &mut Memory::default(),
        "Make the house comfortable",
        &cancel,
    )
    .await;

    assert_eq!(result, Err(AssistantError::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// Prints each tool call the real model proposes.
struct PrintingChat<'a>(Provider<'a>);

impl Chat for PrintingChat<'_> {
    async fn chat(
        &self,
        messages: &[ChatMessage],
        tools: &Value,
    ) -> Result<Completion, InferenceError> {
        let completion = self.0.chat(messages, tools).await?;
        for call in &completion.message.tool_calls {
            println!("    {} {}", call.function.name, call.function.arguments);
        }
        Ok(completion)
    }
}

fn real_engine() -> (Engine, ModelSpec) {
    let path = std::path::PathBuf::from(std::env::var("LUNA_TEST_MODEL").unwrap());
    let runtime = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(
        "binaries/llama-server-{}{}",
        env!("LUNA_TARGET_TRIPLE"),
        std::env::consts::EXE_SUFFIX
    ));
    let engine = Engine::new(
        runtime,
        std::env::temp_dir().join("luna-real-model.pid"),
        std::env::temp_dir().join("luna-real-model-cache"),
    );
    let qwen = crate::models::catalog::find("qwen3-8b").unwrap();
    let mut chat = qwen.chat.clone();
    if let Ok(temperature) = std::env::var("LUNA_TEST_TEMPERATURE") {
        chat.temperature = temperature.parse().unwrap();
    }
    let spec = ModelSpec {
        id: qwen.id.clone(),
        path,
        context_length: 4096,
        chat,
    };
    (engine, spec)
}

/// Pauses between real-model requests so a fanless laptop is not measured while throttled.
async fn cool_down() {
    let seconds = std::env::var("LUNA_TEST_COOLDOWN").map_or(0, |value| value.parse().unwrap());
    tokio::time::sleep(Duration::from_secs(seconds)).await;
}

/// Repeats complex requests on fresh conversations: `cargo test accuracy -- --ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn accuracy_with_real_model() {
    let (engine, spec) = real_engine();
    let model = PrintingChat(Provider::Local {
        engine: &engine,
        spec: spec.clone(),
    });
    let runs: usize = std::env::var("LUNA_TEST_RUNS").map_or(3, |runs| runs.parse().unwrap());
    for request in [
        "It's too bright in the living room.",
        "Turn off everything downstairs except the hallway light.",
        "I'm heading to bed.",
        "Make the house comfortable.",
        "Who wrote Hamlet?",
        "What's the temperature in the bedroom?",
        "Which lights are on?",
    ] {
        if std::env::var("LUNA_TEST_ONLY")
            .is_ok_and(|only| !only.split(',').any(|part| request.contains(part)))
        {
            continue;
        }
        for _ in 0..runs {
            cool_down().await;
            let conversation = Conversation::new();
            let api = conversation.api();
            println!("{request}");
            match conversation.ask_after(&model, &api, &[], request).await {
                Ok(reply) => println!(
                    "  -> {} {:?} ({} ms, {} passes, prompt {} new + {} cached tokens in {:.0} ms, generated {} tokens in {:.0} ms)",
                    reply.text,
                    reply.results,
                    reply.metrics.total.as_millis(),
                    reply.metrics.passes,
                    reply.metrics.inference.prompt_tokens,
                    reply.metrics.inference.cached_tokens,
                    reply.metrics.inference.prompt_ms,
                    reply.metrics.inference.generated_tokens,
                    reply.metrics.inference.generation_ms
                ),
                Err(error) => println!("  -> ERROR {error}"),
            }
        }
    }
    engine.unload().await;
}

/// Requests both benchmarks replay as one conversation.
const BENCHMARK_REQUESTS: &[&str] = &[
    "Turn on the porch light.",
    "Revert that.",
    "Are you sure?",
    "Turn off the kitchen lights.",
    "Is the garage open?",
    "What time is it?",
    "Turn on the porch light.",
    "Make it brighter.",
    "It's too bright in the living room.",
    "Turn off everything downstairs except the hallway light.",
    "I'm heading to bed.",
    "Which lights are on?",
    "What's the temperature in the bedroom?",
    "Is the hallway light on?",
    "Hi Luna, how are you?",
    "Who wrote Hamlet?",
];

/// Real model benchmark: `LUNA_TEST_MODEL=/path/Qwen3-8B-Q4_K_M.gguf cargo test benchmark_with_real -- --ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn benchmark_with_real_model() {
    let (engine, spec) = real_engine();
    let conversation = Conversation::new();
    let api = conversation.api();
    let started = Instant::now();
    let home = Home {
        cache: &conversation.cache,
        api: &api,
        connected: true,
    };
    let warm = warm_up(&engine, &spec, home).await.unwrap();
    println!(
        "load and warm-up: {} ms ({:?})",
        started.elapsed().as_millis(),
        warm
    );
    let model = PrintingChat(Provider::Local {
        engine: &engine,
        spec: spec.clone(),
    });
    benchmark(&model, &conversation, &api).await;
    engine.unload().await;
}

/// The same benchmark with the saved OpenAI key and the test home, never the user's home:
/// `cargo test benchmark_with_cloud -- --ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn benchmark_with_cloud_model() {
    let key = crate::credentials::load_api_key(CloudProvider::OpenAi)
        .unwrap()
        .expect("no OpenAI key saved");
    let model_id = std::env::var("LUNA_TEST_CLOUD_MODEL").unwrap_or_else(|_| "gpt-6-luna".into());
    let client = CloudClient::new(Endpoints::default(), DEFAULT_TIMEOUT).unwrap();
    let model = PrintingChat(Provider::Cloud {
        client: &client,
        model: catalog::cloud_model(CloudProvider::OpenAi, &model_id).unwrap(),
        key,
    });
    let conversation = Conversation::new();
    let api = conversation.api();
    benchmark(&model, &conversation, &api).await;
}

async fn benchmark(model: &impl Chat, conversation: &Conversation, api: &FakeHomeAssistant<'_>) {
    let mut history: Vec<Interaction> = Vec::new();
    for request in BENCHMARK_REQUESTS {
        cool_down().await;
        match conversation.ask_after(model, api, &history, request).await {
            Ok(reply) => {
                println!(
                    "{:>6} ms {:?} | {request} -> {} {:?}{}\n         {}",
                    reply.metrics.total.as_millis(),
                    reply.metrics.route,
                    reply.text,
                    reply.results,
                    if reply.confirmation.is_empty() {
                        ""
                    } else {
                        " [confirm]"
                    },
                    reply.metrics
                );
                history.push(Interaction {
                    id: history.len() as i64,
                    created_at: now_millis(),
                    request: (*request).into(),
                    response: reply.text,
                    results: reply.results,
                    awaiting_confirmation: !reply.confirmation.is_empty(),
                });
            }
            Err(error) => println!("ERROR | {request} -> {error}"),
        }
    }
    let called: Vec<String> = api
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| {
            format!(
                "{}.{} {:?} {:?}",
                call.domain, call.service, call.entity_ids, call.data
            )
        })
        .collect();
    println!("service calls:\n  {}", called.join("\n  "));
}

/// Replays a user pushing back after a turn that left the AC off:
/// `LUNA_TEST_MODEL=... cargo test pushback -- --ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn pushback_with_real_model() {
    let (engine, spec) = real_engine();
    let model = PrintingChat(Provider::Local {
        engine: &engine,
        spec: spec.clone(),
    });
    // 385 also advertises turn_on and turn_off; 1 is a thermostat that only takes a temperature.
    for features in [385, 1] {
        for _ in 0..3 {
            cool_down().await;
            let conversation = Conversation::new();
            conversation.set(
                "climate.thermostat",
                "off",
                json!({"supported_features": features, "temperature": 26, "current_temperature": 29, "min_temp": 16, "max_temp": 30, "hvac_modes": ["off", "cool", "auto"]}),
            );
            let api = conversation.api();
            conversation
                .ask_with(&ScriptedModel::unused(), &api, "Is the thermostat on?")
                .await;
            let history = [Interaction {
                id: 1,
                created_at: now_millis(),
                request: "Turn it on and set it to 26".into(),
                response: "Thermostat is set to 26°.".into(),
                results: vec![],
                awaiting_confirmation: false,
            }];
            println!("features {features}: Right. I said turn it on?");
            match conversation
                .ask_after(&model, &api, &history, "Right. I said turn it on?")
                .await
            {
                Ok(reply) => println!(
                    "  -> {} (thermostat is now {})",
                    reply.text,
                    conversation.state("climate.thermostat")
                ),
                Err(error) => println!("  -> ERROR {error}"),
            }
        }
    }
    engine.unload().await;
}

/// Measures a fresh launch with and without a saved prompt:
/// `LUNA_TEST_MODEL=... cargo test prompt_cache -- --ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn prompt_cache_with_real_model() {
    let (engine, spec) = real_engine();
    let cache = std::env::temp_dir().join("luna-real-model-cache");
    let _ = std::fs::remove_dir_all(&cache);
    std::fs::create_dir_all(&cache).unwrap();
    let conversation = Conversation::new();
    let api = conversation.api();
    let model = Provider::Local {
        engine: &engine,
        spec: spec.clone(),
    };
    for launch in ["without a saved prompt", "with the saved prompt"] {
        cool_down().await;
        let started = Instant::now();
        let home = Home {
            cache: &conversation.cache,
            api: &api,
            connected: true,
        };
        let warmup = warm_up(&engine, &spec, home).await.unwrap();
        let ready = started.elapsed();
        let reply = conversation
            .ask_after(&model, &api, &[], "It's too bright in the living room.")
            .await
            .unwrap();
        println!(
            "{launch}: ready in {} ms ({warmup:?}); first request {} ms, prompt {} new + {} cached tokens",
            ready.as_millis(),
            reply.metrics.total.as_millis(),
            reply.metrics.inference.prompt_tokens,
            reply.metrics.inference.cached_tokens
        );
        engine.unload().await;
    }
    cool_down().await;
    let reply = conversation
        .ask_after(&model, &api, &[], "It's too bright in the living room.")
        .await
        .unwrap();
    println!(
        "request before any warm-up, with the saved prompt: {} ms including load, prompt {} new + {} cached tokens",
        reply.metrics.total.as_millis(),
        reply.metrics.inference.prompt_tokens,
        reply.metrics.inference.cached_tokens
    );
    engine.unload().await;
    let saved: Vec<_> = std::fs::read_dir(&cache).unwrap().flatten().collect();
    assert_eq!(saved.len(), 1);
}

#[tokio::test]
async fn follow_up_questions_reuse_the_previous_question_without_the_model() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    conversation.ask(&model, "Is the porch light on?").await;
    assert_eq!(
        conversation.ask(&model, "What about the AC?").await.text,
        "Thermostat is set to heat."
    );
}

#[tokio::test]
async fn follow_ups_after_other_turns_go_to_the_model() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![text("The AC is set to heat.")]);
    conversation
        .ask(&ScriptedModel::unused(), "What time is it?")
        .await;
    let reply = conversation.ask(&model, "What about the AC?").await;
    assert_eq!(reply.metrics.route, Route::Model);
}

#[tokio::test]
async fn answers_to_which_one_finish_the_original_request_without_the_model() {
    let conversation = Conversation::new();
    conversation.set(
        "light.back_porch",
        "off",
        json!({"friendly_name": "Back Porch"}),
    );
    let model = ScriptedModel::unused();
    let asked = conversation.ask(&model, "Turn on the porch light").await;
    assert!(asked.text.starts_with("Which one"), "{}", asked.text);
    conversation.ask(&model, "the first one").await;
    assert_eq!(conversation.state("light.back_porch"), "on");

    let conversation = Conversation::new();
    conversation.set(
        "light.back_porch",
        "off",
        json!({"friendly_name": "Back Porch"}),
    );
    conversation.ask(&model, "Turn on the porch light").await;
    conversation.ask(&model, "front").await;
    assert_eq!(conversation.state("light.front_porch"), "on");
    assert_eq!(conversation.state("light.back_porch"), "off");
}

#[tokio::test]
async fn questions_about_a_few_devices_answer_for_each() {
    let conversation = Conversation::new();
    conversation.set(
        "light.back_porch",
        "on",
        json!({"friendly_name": "Back Porch"}),
    );
    let reply = conversation
        .ask(&ScriptedModel::unused(), "Is the porch light on?")
        .await;
    assert!(
        reply.text.contains("Back Porch") && reply.text.contains("Front Porch"),
        "{}",
        reply.text
    );
}

#[tokio::test]
async fn a_device_word_prefers_devices_of_that_kind() {
    let conversation = Conversation::new();
    conversation.set(
        "switch.thermostat_display_ac",
        "on",
        json!({"friendly_name": "AC Display light"}),
    );
    let reply = conversation
        .ask(&ScriptedModel::unused(), "Is the AC on?")
        .await;
    assert_eq!(reply.text, "Yes, it's set to heat.");
    assert_eq!(conversation.memory().referenced[0].id, "climate.thermostat");
}

#[tokio::test]
async fn exclusions_the_user_never_asked_for_are_rejected() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![
        tool_call(
            "control",
            json!({"action": "turn_on", "target": {"domains": ["light"], "exclude_entities": ["light.hallway"]}}),
        ),
        text("Which lights?"),
    ]);
    let api = conversation.api();
    let reply = conversation
        .ask_with(&model, &api, "Brighten up the place")
        .await;
    assert_eq!(reply.text, "Which lights?");
    assert!(api.calls.lock().unwrap().is_empty());
}

/// Everyday phrasings that must never wait on the model. Each case is one conversation.
#[tokio::test]
async fn everyday_requests_are_answered_without_the_model() {
    let single: &[&str] = &[
        "turn on the porch light",
        "turn the porch light on",
        "porch light on",
        "porch light off",
        "switch off the kitchen light",
        "can you turn off the kitchen light",
        "could you please turn off the kitchen light",
        "please turn off the kitchen light",
        "turn off kitchen light please",
        "kitchen light off please",
        "turn off the light in the kitchen",
        "turn the kitchen lights off",
        "shut the garage",
        "close the garage door",
        "open the blinds",
        "is the garage open",
        "is the garage door closed?",
        "is the front door locked",
        "is the porch light on?",
        "it's the porch light on",
        "are the kitchen lights on",
        "is the tv on",
        "check the garage",
        "garage status",
        "what's the status of the front door",
        "what is the temperature in the bedroom",
        "how warm is the bedroom",
        "bedroom temperature",
        "what's the temperature on the thermostat",
        "what's the thermostat set to",
        "set the thermostat to 21",
        "set the hallway light to 50%",
        "dim the hallway light to 30%",
        "make the hallway light 40%",
        "set hallway brightness to 60",
        "what time is it",
        "lock the front door",
        "unlock the front door",
        "thanks",
        "thank you luna",
        "make the hallway light brighter",
        "dim the hallway light",
        "it's too bright in the living room",
        "make the thermostat a bit warmer",
        "it's too cold in the hallway",
        "is the t v on",
        "never mind, turn off the kitchen light",
    ];
    let conversations: &[&[&str]] = &[
        &["is the porch light on", "turn it on"],
        &["turn on the porch light", "turn it off"],
        &["turn on the porch light", "revert that"],
        &["turn on the porch light", "undo"],
        &["turn on the porch light", "sorry. turn it back off"],
        &["turn on the porch light", "turn it back off please"],
        &["turn on the porch light", "turn it on again"],
        &["is the porch light on", "what about the kitchen light"],
        &["is the porch light on", "and the kitchen?"],
        &["is the porch light on", "how about the hallway"],
        &["is the porch light on", "are you sure"],
        &["is the porch light on", "it's on I think"],
        &["is the porch light on", "no it is off"],
        &["set the thermostat to 21", "set it back to 20"],
        &["set the thermostat to 21", "make it 22"],
        &["set the thermostat to 21", "actually 22"],
        &["turn off the kitchen light", "and the hallway"],
        &["turn off the kitchen light", "the hallway too"],
        &["is the hallway light on", "make it brighter"],
        &["is the hallway light on", "dim it"],
        &["is the hallway light on", "a little darker"],
        &["set the thermostat to 21", "a bit cooler"],
        &["dim the hallway light", "and the living room"],
        &["turn on the porch light", "never mind, turn it off"],
    ];
    let with_two_porches: &[&[&str]] = &[
        &["turn on the porch light", "the front one"],
        &["turn on the porch light", "front porch"],
        &["turn on the porch light", "first one"],
        &["turn on the porch light", "both"],
        &["turn on the porch light", "the second one"],
    ];

    let mut cases: Vec<(bool, Vec<&str>)> = single.iter().map(|r| (false, vec![*r])).collect();
    cases.extend(conversations.iter().map(|turns| (false, turns.to_vec())));
    cases.extend(with_two_porches.iter().map(|turns| (true, turns.to_vec())));

    let mut failures = Vec::new();
    for (two_porches, turns) in cases {
        let conversation = Conversation::new();
        conversation.set(
            "light.front_porch",
            "off",
            json!({"friendly_name": "Front Porch"}),
        );
        if two_porches {
            conversation.set(
                "light.back_porch",
                "off",
                json!({"friendly_name": "Back Porch"}),
            );
        }
        for turn in &turns {
            let model = ScriptedModel::new(vec![text("model")]);
            let reply = conversation.ask(&model, turn).await;
            if reply.metrics.route != Route::Direct {
                failures.push(format!("{turns:?} at {turn:?}"));
                break;
            }
        }
    }
    assert!(
        failures.is_empty(),
        "sent to the model:\n{}",
        failures.join("\n")
    );
}

#[tokio::test]
async fn relative_changes_step_from_each_device_level() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    let brightness = |id: &str| {
        let home = conversation.cache.read();
        let raw = home.entity(id).unwrap().attributes["brightness"]
            .as_f64()
            .unwrap();
        (raw * 100.0 / 255.0).round()
    };

    conversation.ask(&model, "Is the hallway light on?").await;
    conversation.ask(&model, "Make it brighter").await;
    assert_eq!(brightness("light.hallway"), 75.0);

    conversation
        .ask(&model, "It's too bright in the living room")
        .await;
    assert_eq!(brightness("light.living_room_lamp"), 75.0);

    conversation.ask(&model, "Make the thermostat warmer").await;
    let target = conversation
        .cache
        .read()
        .entity("climate.thermostat")
        .unwrap()
        .attributes["temperature"]
        .as_f64();
    assert_eq!(target, Some(21.0));
}

#[tokio::test]
async fn dimming_a_light_that_is_off_is_left_to_the_model() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![text("It's already off.")]);
    let reply = conversation.ask(&model, "Dim the bedroom light").await;
    assert_eq!(reply.metrics.route, Route::Model);
    assert_eq!(conversation.state("light.bedroom"), "off");
}

#[tokio::test]
async fn an_announced_action_without_a_tool_call_is_never_reported() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![
        text("I'll turn off the lights."),
        text("I'll do that now."),
        text("I’ll get right on it."),
        text("Let me handle that."),
    ]);
    let reply = conversation.ask(&model, "I'm heading to bed").await;
    assert_eq!(reply.text, NOT_DONE);
    assert!(
        model.received.lock().unwrap()[1]
            .iter()
            .any(|message| message.content == ACT_DONT_NARRATE)
    );
}

#[tokio::test]
async fn actions_are_reported_when_the_model_runs_out_of_steps() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![
        tool_call(
            "control",
            json!({"action": "turn_off", "target": {"entities": ["light.hallway"]}}),
        ),
        tool_call("get_states", json!({"target": {"areas": ["kitchen"]}})),
        tool_call("get_states", json!({"target": {"areas": ["kitchen"]}})),
        tool_call("get_states", json!({"target": {"areas": ["kitchen"]}})),
        tool_call("get_states", json!({"target": {"areas": ["kitchen"]}})),
    ]);
    let reply = conversation
        .ask(&model, "Turn off the hallway and check the kitchen")
        .await;
    assert_eq!(conversation.state("light.hallway"), "off");
    assert!(reply.text.contains("Hallway"), "{}", reply.text);
}

fn add_porch_automation(conversation: &Conversation) {
    conversation.set(
        "automation.porch_on_at_sunset",
        "on",
        json!({"friendly_name": "Porch on at sunset", "last_triggered": "2026-12-03T17:20:01.123456+00:00"}),
    );
}

#[tokio::test]
async fn automations_that_use_a_device_are_described_with_what_they_do() {
    let conversation = Conversation::new();
    add_porch_automation(&conversation);
    let api = conversation.api();
    api.answers.lock().unwrap().extend([
        (
            Query::Related {
                entity_id: "light.front_porch".into(),
            },
            json!({"automation": ["automation.porch_on_at_sunset"], "area": ["front_porch"]}),
        ),
        (
            Query::AutomationConfig {
                entity_id: "automation.porch_on_at_sunset".into(),
            },
            json!({"config": {"id": "1", "alias": "Porch on at sunset", "triggers": [{"trigger": "sun", "event": "sunset"}], "actions": [{"action": "light.turn_on", "target": {"entity_id": "light.front_porch"}}]}}),
        ),
    ]);
    let model = ScriptedModel::new(vec![
        tool_call(
            "get_details",
            json!({"topic": "automations", "target": {"entities": ["light.front_porch"]}}),
        ),
        text("Yes, Porch on at sunset turns it on every evening."),
    ]);
    let reply = conversation
        .ask_with(&model, &api, "Is there an automation for the porch light?")
        .await;
    assert_eq!(
        reply.text,
        "Yes, Porch on at sunset turns it on every evening."
    );
    let result = model.last_message().content;
    assert!(
        result.starts_with("- Porch on at sunset [automation.porch_on_at_sunset]: on, last ran "),
        "{result}"
    );
    assert!(result.contains(r#""event":"sunset""#), "{result}");
    assert!(!result.contains(r#""id""#), "{result}");
}

#[tokio::test]
async fn details_home_assistant_refuses_are_explained() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![
        tool_call(
            "get_details",
            json!({"topic": "automations", "target": {"entities": ["light.front_porch"]}}),
        ),
        text("I need an administrator token to see automations."),
    ]);
    conversation
        .ask(&model, "Is there an automation for the porch light?")
        .await;
    assert!(
        model
            .last_message()
            .content
            .contains("administrator access token")
    );
}

#[tokio::test]
async fn device_details_come_from_the_device_registry() {
    let conversation = Conversation::new();
    let model = ScriptedModel::new(vec![
        tool_call(
            "get_details",
            json!({"topic": "device", "target": {"entities": ["light.living_room_lamp"]}}),
        ),
        text("It's a TP-Link L530 on firmware 1.3.1."),
    ]);
    conversation
        .ask(&model, "What firmware is the lamp on?")
        .await;
    let result = model.last_message().content;
    assert!(
        result.contains("- Device Living Room Lamp: TP-Link L530 Series, firmware 1.3.1, hardware 1.0, in Living Room, MAC e8:48:b8:00:00:01"),
        "{result}"
    );
    assert!(result.contains("[light.living_room_lamp]"), "{result}");
}

#[tokio::test]
async fn recent_activity_says_what_caused_each_change() {
    let conversation = Conversation::new();
    let api = conversation.api();
    let three_hours_ago = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
        - 3.0 * 3600.0;
    api.answers.lock().unwrap().push((
        Query::Logbook {
            entity_ids: vec!["light.front_porch".into()],
            start_time: String::new(),
        },
        json!([{"when": three_hours_ago, "entity_id": "light.front_porch", "name": "Front Porch", "state": "off",
            "context_entity_id": "automation.lights_off_at_sunrise", "context_entity_id_name": "Lights off at sunrise"}]),
    ));
    let model = ScriptedModel::new(vec![
        tool_call(
            "get_details",
            json!({"topic": "activity", "target": {"entities": ["light.front_porch"]}}),
        ),
        text("Lights off at sunrise turned it off about 3 hours ago."),
    ]);
    conversation
        .ask_with(&model, &api, "Why did the porch light turn off?")
        .await;
    let result = model.last_message().content;
    assert!(
        result.contains("- Front Porch: off, 3 h ago (by automation Lights off at sunrise)"),
        "{result}"
    );
}

#[tokio::test]
async fn changing_an_automation_always_asks_first() {
    let conversation = Conversation::new();
    add_porch_automation(&conversation);
    let api = conversation.api();
    let model = ScriptedModel::new(vec![tool_call(
        "control",
        json!({"action": "turn_off", "target": {"entities": ["automation.porch_on_at_sunset"]}}),
    )]);
    let reply = conversation
        .ask_with(&model, &api, "Turn off the porch automation")
        .await;
    assert_eq!(reply.confirmation.len(), 1);
    assert_eq!(reply.text, "Turn off Porch on at sunset?");
    assert!(api.calls.lock().unwrap().is_empty());
    assert_eq!(conversation.state("automation.porch_on_at_sunset"), "on");
}

#[tokio::test]
async fn broad_requests_never_change_automations() {
    let conversation = Conversation::new();
    add_porch_automation(&conversation);
    let request: ControlRequest =
        serde_json::from_value(json!({"action": "turn_off", "target": {"everywhere": true}}))
            .unwrap();
    let plan = actions::plan(&conversation.cache.read(), &request).unwrap();
    assert!(
        plan.entities
            .iter()
            .all(|entity| entity.id != "automation.porch_on_at_sunset")
    );
}

/// A router's Wi-Fi switches, which Home Assistant marks as configuration entities.
fn add_router(conversation: &Conversation) {
    for (id, name, value) in [
        ("switch.guest_wifi_2_4g", "Guest WIFI 2.4G", "on"),
        ("switch.guest_wifi_5g", "Guest WIFI 5G", "off"),
        ("switch.iot_wifi_5g", "IoT WIFI 5G", "off"),
    ] {
        conversation.set(id, value, json!({"friendly_name": name}));
        conversation
            .cache
            .update(|home| home.register_configuration(id));
    }
}

#[tokio::test]
async fn router_wifi_is_read_and_switched_without_the_model() {
    let conversation = Conversation::new();
    add_router(&conversation);
    let model = ScriptedModel::unused();

    let answer = conversation
        .ask(&model, "It's the guest wifi enabled")
        .await;
    let switched = conversation.ask(&model, "Can you turn on the 5G").await;

    assert_eq!(model.passes(), 0);
    assert_eq!(answer.metrics.route, Route::Direct);
    assert_eq!(
        answer.text,
        "Yes, but only the 2.4G. Want me to turn on the 5G too?"
    );
    assert_eq!(switched.metrics.route, Route::Direct);
    assert_eq!(conversation.state("switch.guest_wifi_5g"), "on");
    assert_eq!(conversation.state("switch.iot_wifi_5g"), "off");
}

#[tokio::test]
async fn yes_accepts_luna_s_offer_and_anything_else_drops_it() {
    let conversation = Conversation::new();
    add_router(&conversation);
    let model = ScriptedModel::unused();

    conversation.ask(&model, "Is the guest wifi on?").await;
    let accepted = conversation.ask(&model, "Yes please").await;
    assert_eq!(accepted.metrics.route, Route::Direct);
    assert_eq!(conversation.state("switch.guest_wifi_5g"), "on");
    assert_eq!(conversation.state("switch.iot_wifi_5g"), "off");

    conversation.ask(&model, "Turn off the guest wifi 5G").await;
    conversation.ask(&model, "Is the guest wifi on?").await;
    assert_eq!(conversation.ask(&model, "No").await.text, "Okay.");
    assert_eq!(conversation.state("switch.guest_wifi_5g"), "off");
    assert!(conversation.memory().offer.is_none());
}

#[tokio::test]
async fn a_name_that_fits_several_devices_still_asks_without_context() {
    let conversation = Conversation::new();
    add_router(&conversation);
    let reply = conversation
        .ask(&ScriptedModel::unused(), "Turn on the 5G")
        .await;
    assert!(reply.text.starts_with("Which one"), "{}", reply.text);
    assert_eq!(conversation.state("switch.guest_wifi_5g"), "off");
}

#[tokio::test]
async fn temperature_questions_read_the_temperature() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    assert_eq!(
        conversation
            .ask(&model, "How warm is the bedroom?")
            .await
            .text,
        "Bedroom temperature is 18.2°C."
    );
    assert_eq!(
        conversation
            .ask(&model, "what's the temperature on the thermostat")
            .await
            .text,
        "Thermostat is 19.5°, set to 20°."
    );
}

#[tokio::test]
async fn follow_ups_repeat_a_command_and_both_picks_every_choice() {
    let conversation = Conversation::new();
    let model = ScriptedModel::unused();
    conversation.ask(&model, "turn off the kitchen light").await;
    conversation.ask(&model, "the hallway too").await;
    assert_eq!(conversation.state("light.hallway"), "off");

    conversation.set(
        "light.front_porch",
        "off",
        json!({"friendly_name": "Front Porch"}),
    );
    conversation.set(
        "light.back_porch",
        "off",
        json!({"friendly_name": "Back Porch"}),
    );
    conversation.ask(&model, "turn on the porch light").await;
    conversation.ask(&model, "both").await;
    assert_eq!(conversation.state("light.front_porch"), "on");
    assert_eq!(conversation.state("light.back_porch"), "on");
}

#[tokio::test]
async fn blinds_never_match_the_garage_door() {
    let conversation = Conversation::new();
    conversation
        .ask(&ScriptedModel::unused(), "open the blinds")
        .await;
    assert_eq!(conversation.state("cover.garage_door"), "closed");
}
