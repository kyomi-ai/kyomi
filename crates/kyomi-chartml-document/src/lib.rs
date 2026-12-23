// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared ChartML 6 document component handling.
//!
//! A ChartML fenced block can contain one component or a YAML array of
//! components. Document-scoped `type: style` and `type: config` components must
//! be registered on the `ChartML` instance that resolves every chart in the
//! document; ChartML 6 rejects a chart that references a named style from
//! another component unless it is registered. This module is the single
//! implementation used by the browser renderer, chart builder/WYSIWYG previews
//! and server-side render paths.
//!
//! Only valid `style`/`config` components accepted by
//! [`ChartML::register_component`] are separated from chart items. Other or
//! malformed items stay in the chart item list so callers keep their existing
//! error behavior instead of silently dropping them.

use std::collections::HashMap;

use chartml_core::ChartML;
use chartml_core::spec::{ChartMLSpec, Component};

/// A parsed ChartML block: renderable chart items (with their original
/// sequence indexes) plus document-scoped style/config components validated
/// for registration on the `ChartML` instance.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChartMLBlockParts {
    /// One YAML spec per chart item (or item kept as its existing error path).
    pub yamls: Vec<String>,
    /// Original zero-based index in the block sequence for each `yamls` item.
    pub chart_indices: Vec<usize>,
    /// Valid document-scoped `style` and `config` components.
    pub components: Vec<String>,
    /// Number of entries in the original block sequence (1 for a mapping).
    pub array_len: usize,
}

/// Split a ChartML block into `(original sequence length, [(array_index, YAML)])`.
/// A mapping/failed parse returns one entry at index 0 with `array_len == 1`.
fn split_chartml_entries(block_content: &str) -> (usize, Vec<(usize, String)>) {
    match serde_yaml::from_str::<serde_yaml::Value>(block_content) {
        Ok(serde_yaml::Value::Sequence(items)) => {
            let array_len = items.len();
            let per_item: Vec<(usize, String)> = items
                .iter()
                .enumerate()
                .filter_map(|(index, v)| serde_yaml::to_string(v).ok().map(|yaml| (index, yaml)))
                .collect();
            if per_item.is_empty() {
                (1, vec![(0, block_content.to_string())])
            } else {
                (array_len, per_item)
            }
        }
        _ => (1, vec![(0, block_content.to_string())]),
    }
}

/// Parse a ```chartml``` block. If the YAML top-level value is a Sequence,
/// return each item re-serialized to its own YAML string. If it's a Mapping
/// (or fails to parse), return a single-element vec containing the original
/// block content unchanged.
pub fn split_chartml_block(block_content: &str) -> Vec<String> {
    split_chartml_entries(block_content)
        .1
        .into_iter()
        .map(|(_, yaml)| yaml)
        .collect()
}

/// Is `yaml` a valid document-scoped `style` or `config` component that
/// belongs in the document's `ChartML` scope rather than as a rendered chart?
///
/// Other component types and malformed style/config items stay on the chart
/// item path so callers preserve their existing behavior.
fn chartml_component_yaml(yaml: &str) -> Option<String> {
    let parsed = chartml_core::parse(yaml).ok()?;
    let ChartMLSpec::Single(component) = parsed else {
        return None;
    };
    if !matches!(
        component.as_ref(),
        Component::Style(_) | Component::Config(_)
    ) {
        return None;
    }
    ChartML::new().register_component(yaml).ok()?;
    Some(yaml.to_string())
}

/// Split a ChartML block into renderable chart items and document-scoped
/// components. Non-chart components are registered in the document's
/// `ChartML` scope, not rendered as chart cards. Chart items keep their
/// original sequence index so edit/delete/splice callbacks address the exact
/// item in the source YAML.
pub fn split_chartml_render_block(block_content: &str) -> ChartMLBlockParts {
    let (array_len, entries) = split_chartml_entries(block_content);
    let mut yamls = Vec::new();
    let mut chart_indices = Vec::new();
    let mut components = Vec::new();
    for (array_index, yaml) in entries {
        if let Some(component) = chartml_component_yaml(&yaml) {
            components.push(component);
        } else {
            yamls.push(yaml);
            chart_indices.push(array_index);
        }
    }
    ChartMLBlockParts {
        yamls,
        chart_indices,
        components,
        array_len,
    }
}

/// Replace `{{param_id}}` placeholders with dashboard parameter values.
///
/// Operates on raw text — when applied to a chart's YAML, every occurrence of
/// `{{key}}` (in `query:` fields, `title:`, `arguments:`, anywhere else) is
/// substituted before the YAML is parsed, so an unquoted placeholder takes the
/// value's YAML type. The browser and the server-rendered charts both use this.
pub fn substitute_params(yaml: &str, params: &HashMap<String, String>) -> String {
    let mut result = yaml.to_string();
    for (key, value) in params {
        result = result.replace(&format!("{{{{{key}}}}}"), value);
    }
    result
}

/// Register document-scoped `type: style` and `type: config` components on a
/// ChartML instance in source order.
///
/// ChartML 6 resolves named styles and configs from the instance scope as well
/// as from a single document, so registering the dashboard's components here
/// makes them apply to every chart Card/ChartMLChart in the document.
pub fn register_chartml_components(
    chartml: &mut ChartML,
    components: &[String],
) -> Result<(), String> {
    for component in components {
        chartml
            .register_component(component)
            .map_err(|error| format!("Could not register ChartML component: {error}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_separates_components_from_charts_and_keeps_indexes() {
        let block = r##"- type: style
  version: 1
  name: compact
  height: 275
- type: config
  version: 1
  style: compact
- type: chart
  version: 1
  title: Revenue
  data:
    provider: inline
    rows: []
  visualize:
    type: bar
"##;
        let parts = split_chartml_render_block(block);
        assert_eq!(parts.array_len, 3);
        assert_eq!(parts.yamls.len(), 1);
        assert_eq!(parts.chart_indices, vec![2]);
        assert_eq!(parts.components.len(), 2);
    }

    #[test]
    fn invalid_component_stays_visible_as_chart_item() {
        let block = r##"- type: style
  version: 1
  name: broken
  height: 275
  colors: not-a-list
- type: chart
  version: 1
  title: Revenue
  data:
    provider: inline
    rows: []
  visualize:
    type: bar
"##;
        let parts = split_chartml_render_block(block);
        assert!(parts.components.is_empty());
        assert_eq!(parts.yamls.len(), 2);
        assert_eq!(parts.chart_indices, vec![0, 1]);
    }

    #[test]
    fn registered_components_resolve_named_style_and_config() {
        let block = r##"- type: style
  version: 1
  name: compact
  height: 275
  colors: ["#112233", "#445566"]
- type: config
  version: 1
  style: compact
- type: chart
  version: 1
  title: Revenue
  data:
    provider: inline
    rows: []
  visualize:
    type: bar
"##;
        let parts = split_chartml_render_block(block);
        let mut chartml = ChartML::new();
        register_chartml_components(&mut chartml, &parts.components)
            .expect("document components register");
        let spec = chartml
            .resolve_chart_from_yaml(&parts.yamls[0], None)
            .expect("named config resolves");
        let style = spec.visualize.style.expect("resolved style");
        assert_eq!(style.height, Some(275.0));
        assert_eq!(
            style.colors,
            Some(vec!["#112233".to_string(), "#445566".to_string()])
        );
    }

    #[test]
    fn split_block_keeps_existing_mapping_and_sequence_behavior() {
        assert_eq!(split_chartml_block("type: chart\ntitle: A\n"), vec!["type: chart\ntitle: A\n"]);
        let parts = split_chartml_block("- type: chart\n  title: A\n- type: chart\n  title: B\n");
        assert_eq!(parts.len(), 2);
        assert!(parts[0].contains("title: A"));
        assert!(parts[1].contains("title: B"));
    }
}
