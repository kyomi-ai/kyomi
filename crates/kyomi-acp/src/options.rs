// SPDX-License-Identifier: AGPL-3.0-or-later

//! Reads the two agent options Kyomi shows, model and effort, out of an ACP
//! `configOptions` list (design §4.8).
//!
//! They are found by category (`model`, `thought_level`), never by option id or
//! agent name, so any ACP agent works the same way. Kyomi keeps no list of its
//! own: every name, value and group here is the agent's.

use kyomi_types::local_agent::{
    AgentOptionGroup, AgentOptionKind, AgentOptionSelect, AgentOptionValue, AgentOptionsState,
};

use crate::connection::schema::{
    SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelect,
    SessionConfigSelectOption, SessionConfigSelectOptions,
};

/// The first `select` option of this kind's category, with its id.
fn select_of(
    options: &[SessionConfigOption],
    kind: AgentOptionKind,
) -> Option<(&SessionConfigOption, &SessionConfigSelect)> {
    let category = match kind {
        AgentOptionKind::Model => SessionConfigOptionCategory::Model,
        AgentOptionKind::Effort => SessionConfigOptionCategory::ThoughtLevel,
    };
    options.iter().find_map(|option| match &option.kind {
        SessionConfigKind::Select(select) if option.category.as_ref() == Some(&category) => {
            Some((option, select))
        }
        _ => None,
    })
}

/// The id to send `session/set_config_option` for, when the agent offers it.
pub fn config_id(options: &[SessionConfigOption], kind: AgentOptionKind) -> Option<String> {
    select_of(options, kind).map(|(option, _)| option.id.0.to_string())
}

/// The model and effort as the UI shows them.
pub fn options_state(options: &[SessionConfigOption]) -> AgentOptionsState {
    AgentOptionsState {
        model: view_of(options, AgentOptionKind::Model),
        effort: view_of(options, AgentOptionKind::Effort),
    }
}

fn view_of(options: &[SessionConfigOption], kind: AgentOptionKind) -> Option<AgentOptionSelect> {
    let (_, select) = select_of(options, kind)?;
    let groups: Vec<AgentOptionGroup> = match &select.options {
        SessionConfigSelectOptions::Ungrouped(values) => vec![AgentOptionGroup {
            name: None,
            values: values.iter().map(value_of).collect(),
        }],
        SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .map(|group| AgentOptionGroup {
                name: Some(group.name.clone()),
                values: group.options.iter().map(value_of).collect(),
            })
            .collect(),
        // A shape this schema version does not know offers nothing to choose.
        _ => return None,
    };
    let current_id = select.current_value.0.to_string();
    let current = groups
        .iter()
        .flat_map(|group| group.values.iter())
        .find(|offered| offered.value == current_id)
        .cloned()
        // An agent may report a value it does not list; its id is its only name.
        .unwrap_or_else(|| AgentOptionValue {
            value: current_id.clone(),
            name: current_id,
        });
    Some(AgentOptionSelect { current, groups })
}

fn value_of(option: &SessionConfigSelectOption) -> AgentOptionValue {
    AgentOptionValue {
        value: option.value.0.to_string(),
        name: option.name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn parse(value: Value) -> Vec<SessionConfigOption> {
        serde_json::from_value(value).expect("valid config options")
    }

    fn select(id: &str, category: &str, current: &str, options: Value) -> Value {
        json!({"id": id, "name": id, "category": category, "type": "select",
               "currentValue": current, "options": options})
    }

    #[test]
    fn options_are_found_by_category_not_by_id() {
        let options = parse(json!([
            select("mode", "mode", "build", json!([{"value": "build", "name": "Build"}])),
            select("zz", "model", "m1", json!([{"value": "m1", "name": "Model One"}])),
            select("yy", "thought_level", "hi", json!([{"value": "hi", "name": "High"}])),
        ]));
        let state = options_state(&options);
        assert_eq!(state.model.expect("model").current.name, "Model One");
        assert_eq!(state.effort.expect("effort").current.name, "High");
        assert_eq!(config_id(&options, AgentOptionKind::Model).as_deref(), Some("zz"));
        assert_eq!(config_id(&options, AgentOptionKind::Effort).as_deref(), Some("yy"));
    }

    #[test]
    fn grouped_choices_keep_the_agents_groups_and_order() {
        let options = parse(json!([select(
            "model",
            "model",
            "b",
            json!([
                {"group": "one", "name": "Provider One", "options": [{"value": "a", "name": "A"}]},
                {"group": "two", "name": "Provider Two", "options": [{"value": "b", "name": "B"}]},
            ])
        )]));
        let model = options_state(&options).model.expect("model");
        let names: Vec<_> = model.groups.iter().map(|g| g.name.as_deref()).collect();
        assert_eq!(names, [Some("Provider One"), Some("Provider Two")]);
        assert_eq!(model.current.name, "B");
        assert_eq!(model.find("a").map(|v| v.name.as_str()), Some("A"));
    }

    #[test]
    fn an_option_that_is_not_offered_is_absent() {
        let options = parse(json!([select(
            "mode",
            "mode",
            "x",
            json!([{"value": "x", "name": "X"}])
        )]));
        assert_eq!(options_state(&options), AgentOptionsState::default());
        assert_eq!(config_id(&options, AgentOptionKind::Model), None);
        assert_eq!(options_state(&[]), AgentOptionsState::default());
    }

    #[test]
    fn a_current_value_the_agent_does_not_list_is_named_by_its_id() {
        let options = parse(json!([select("model", "model", "gone", json!([]))]));
        let model = options_state(&options).model.expect("model");
        assert_eq!(model.current.name, "gone");
    }
}
